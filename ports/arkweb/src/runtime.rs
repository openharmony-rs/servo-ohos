//! The Rust side of the ArkWeb bridge: the servo event-loop thread and per-webview state.
//!
//! Servo and its `WebView`s are `!Send`, so they live entirely on a dedicated "servo-main"
//! thread. Bridge calls arriving on ACE threads are forwarded as [`Action`]s over an mpsc
//! channel; `CreateWebView`/`DestroyWebView` use a response channel to rendezvous. Values the
//! ArkTS side reads synchronously (`getUrl()`, `accessBackward()`, ...) are cached in a shared
//! [`SyncState`] that the [`ArkWebViewDelegate`] updates on the servo thread.
//!
//! Touch, scroll and key input are translated into servo `InputEvent`s here. Presentation is driven
//! by the OHOS display vsync through [`VsyncRefreshDriver`] (one per built `WebView`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_longlong, c_void};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread;

use cookie::Cookie;
use cxx::{CxxString, CxxVector, SharedPtr};
use dpi::PhysicalSize;
use log::{LevelFilter, error, info};
use ohos_abilitykit_sys::runtime::application_context;
use ohos_ime::{AttachOptions, Ime, ImeProxy, RawTextEditorProxy};
use ohos_ime_sys::types::InputMethod_EnterKeyType;
use ohos_vsync::NativeVsync;
use raw_window_handle::{
    DisplayHandle, OhosDisplayHandle, OhosNdkWindowHandle, RawDisplayHandle, RawWindowHandle,
    WindowHandle,
};
use servo::{
    AuthenticationRequest, CompositionEvent, CompositionState, ConsoleLogLevel, CookieSource,
    DevicePoint, DeviceVector2D, EmbedderControl, EmbedderControlId, EventLoopWaker, FilePicker,
    ImeEvent, InputEvent, InputMethodControl, InputMethodType, JSValue, Key, KeyState,
    KeyboardEvent, LoadStatus, MediaSessionActionType, MediaSessionEvent, NamedKey, Opts,
    PermissionFeature, PermissionRequest, Preferences, RefreshDriver, RenderingContext, Scroll,
    SelectElement, SelectElementOptionOrOptgroup, Servo, ServoBuilder, SimpleDialog, TouchEvent,
    TouchEventType, TouchId, TouchPointerType, WebView, WebViewBuilder, WebViewDelegate,
    WindowRenderingContext,
};
use url::Url;

use crate::bridge::ffi::{InitOptions, WebViewClient};

/// A `SharedPtr` to the C++ embedder callback sink, made `Send` so it can travel to the servo
/// thread inside an [`Action`].
struct SendClient(SharedPtr<WebViewClient>);
// SAFETY: the wrapped sink is only ever *invoked* (never mutated concurrently), and ACE's
// NWebHandler implementations are written to be called from the engine thread.
unsafe impl Send for SendClient {}

/// Values the ArkTS side reads synchronously, cached here and updated by [`ArkWebViewDelegate`]
/// on the servo thread.
#[derive(Default)]
struct SyncState {
    url: Mutex<String>,
    title: Mutex<String>,
    progress: AtomicI32,
    can_back: AtomicBool,
    can_fwd: AtomicBool,
    /// Whether an editable element is focused and the soft keyboard is up. Read on ACE threads by
    /// `ServoNWeb::NeedSoftKeyboard` so ACE performs keyboard-avoidance layout; set on the servo
    /// thread from the IME show/hide delegate callbacks.
    ime_active: AtomicBool,
    /// Last media-session playback state, stored as the OHOS `MediaPlaybackState` values
    /// (0 = NONE, 1 = PLAYING, 2 = PAUSED). Read by `ServoNWeb::GetMediaPlaybackState`.
    playback_state: AtomicI32,
}

/// Messages sent from ACE threads to the servo thread. Every variant carries only `Send` data.
enum Action {
    WakeUp,
    /// The OHOS framework signalled a display vsync; `id` selects the webview whose
    /// [`VsyncRefreshDriver`] requested it (see [`on_vsync_cb`]).
    Vsync {
        id: u32,
    },
    CreateWebView {
        id: u32,
        window_handle: usize,
        width: u32,
        height: u32,
        client: SendClient,
        sync: Arc<SyncState>,
        ack: Sender<()>,
    },
    DestroyWebView {
        id: u32,
        ack: Sender<()>,
    },
    LoadUrl {
        id: u32,
        url: String,
    },
    Reload(u32),
    GoBack(u32),
    GoForward(u32),
    GoBackOrForward {
        id: u32,
        step: i32,
    },
    Resize {
        id: u32,
        width: u32,
        height: u32,
    },
    SetThrottled {
        id: u32,
        throttled: bool,
    },
    /// The host application is no longer in the foreground. Carries a channel so
    /// the caller can wait: the application may be frozen once `OnPause` returns.
    ApplicationBackgrounded(std::sync::mpsc::SyncSender<()>),
    Touch {
        id: u32,
        kind: u8,
        x: f32,
        y: f32,
        pointer_id: i32,
    },
    Scroll {
        id: u32,
        dx: f32,
        dy: f32,
    },
    PageScroll {
        id: u32,
        up: bool,
        to_edge: bool,
    },
    /// See the `media_session_action` bridge doc for the `action` values.
    MediaSessionAction {
        id: u32,
        action: i32,
    },
    Focus(u32),
    SetPageZoom {
        id: u32,
        zoom: f32,
    },
    EvaluateJavaScript {
        id: u32,
        code: String,
    },
    EvaluateJavaScriptWithCallback {
        id: u32,
        eval_id: u64,
        code: String,
    },
    Key {
        id: u32,
        key: Key,
        state: KeyState,
    },
    /// Soft-keyboard text committed by the OHOS IME (fired from the IME callback thread).
    ImeInsertText {
        id: u32,
        text: String,
    },
    ImeDeleteForward {
        id: u32,
        len: usize,
    },
    ImeDeleteBackward {
        id: u32,
        len: usize,
    },
    ImeSendEnter {
        id: u32,
    },
    /// The user answered a JS dialog (from the ACE dialog result callback thread).
    ResolveJsDialog {
        dialog_id: u64,
        confirmed: bool,
        value: String,
    },
    /// The user picked (or dismissed) a `<select>` popup (from the ACE popup callback thread).
    ResolveSelectPopup {
        select_id: u64,
        indices: Vec<usize>,
        cancelled: bool,
    },
    /// The user chose files (or dismissed) an `<input type=file>` picker (from the ACE
    /// file-selector value-callback thread).
    ResolveFilePicker {
        picker_id: u64,
        paths: Vec<String>,
        cancelled: bool,
    },
    /// A permission decision from ACE (geolocation callback or access-request object).
    ResolvePermission {
        request_id: u64,
        allow: bool,
    },
    /// HTTP-auth credentials (or cancellation) from ACE.
    ResolveHttpAuth {
        request_id: u64,
        confirmed: bool,
        username: String,
        password: String,
    },
    GetCookie {
        url: String,
        include_http_only: bool,
        ack: Sender<String>,
    },
    SetCookie {
        url: String,
        value: String,
        ack: Sender<bool>,
    },
    ClearCookies {
        ack: Sender<()>,
    },
}

/// Render a JavaScript evaluation result as the string ArkWeb's `runJavaScript` callback expects.
/// Strings pass through verbatim; other scalars use their JS text form; compound values fall back
/// to a debug rendering (structured results are an `ExecuteJavaScriptExt` concern, not wired yet).
fn js_value_to_string(value: &JSValue) -> String {
    match value {
        JSValue::String(string) => string.clone(),
        JSValue::Boolean(boolean) => boolean.to_string(),
        JSValue::Number(number) => crate::convert::format_js_number(*number),
        JSValue::Null => "null".to_owned(),
        JSValue::Undefined => "undefined".to_owned(),
        other => format!("{other:?}"),
    }
}

/// Map an OHOS (ArkUI/MMI) key code plus its unicode value to a servo [`Key`]. Named keys are
/// matched first; any other key with a printable unicode value becomes a `Character`.
fn oh_key_to_servo_key(keycode: i32, unicode: i32) -> Option<Key> {
    let named = match keycode {
        2054 | 2119 => NamedKey::Enter, // KEY_ENTER / KEY_NUMPAD_ENTER
        2055 => NamedKey::Backspace,    // KEY_DEL (deletes backwards)
        2071 => NamedKey::Delete,       // KEY_FORWARD_DEL
        2049 => NamedKey::Tab,          // KEY_TAB
        2070 => NamedKey::Escape,       // KEY_ESCAPE
        2012 => NamedKey::ArrowUp,      // KEY_DPAD_UP
        2013 => NamedKey::ArrowDown,    // KEY_DPAD_DOWN
        2014 => NamedKey::ArrowLeft,    // KEY_DPAD_LEFT
        2015 => NamedKey::ArrowRight,   // KEY_DPAD_RIGHT
        2081 => NamedKey::Home,         // KEY_MOVE_HOME
        2082 => NamedKey::End,          // KEY_MOVE_END
        _ => {
            return crate::convert::printable_char(unicode).map(|c| Key::Character(c.to_string()));
        },
    };
    Some(Key::Named(named))
}

/// Synthesize `count` presses (down+up) of a named key. Used to turn the IME's
/// delete-forward/backward and enter callbacks into Servo key events (Servo edits the focused
/// field in response), mirroring servoshell's OHOS port.
fn ime_press_named(webview: &WebView, key: NamedKey, count: usize) {
    for _ in 0..count {
        webview.notify_input_event(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
            KeyState::Down,
            Key::Named(key),
        )));
        webview.notify_input_event(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
            KeyState::Up,
            Key::Named(key),
        )));
    }
}

static SERVO_CHANNEL: OnceLock<Sender<Action>> = OnceLock::new();
static SYNC_STATES: LazyLock<Mutex<HashMap<u32, Arc<SyncState>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static NEXT_DIALOG_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// JS dialogs (`alert`/`confirm`/`prompt`) awaiting a user response. The `SimpleDialog` is
    /// `!Send` and must be resolved on the servo thread, so it is parked here (both parking, from
    /// the delegate, and resolving, from [`Action::ResolveJsDialog`], run on that thread). ACE
    /// reports the user's choice through the [`WebViewClient`] result callback, which routes back
    /// as an `Action`.
    static JS_DIALOGS: RefCell<HashMap<u64, SimpleDialog>> = RefCell::new(HashMap::new());
}

static NEXT_SELECT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// `<select>` popups awaiting a choice. Like [`JS_DIALOGS`], the `!Send` `SelectElement` is
    /// parked on the servo thread; ACE renders the dropdown itself and reports the picked option
    /// indices through the popup callback, routed back as an `Action`.
    static SELECT_POPUPS: RefCell<HashMap<u64, SelectElement>> = RefCell::new(HashMap::new());
}

/// Resolve a parked `<select>` popup. On a pick, apply the chosen option indices and submit; on
/// cancel, drop the parked element (its `Drop` resubmits the current, unchanged selection).
fn resolve_select_popup(select_id: u64, indices: Vec<usize>, cancelled: bool) {
    SELECT_POPUPS.with(|popups| {
        if let Some(mut select) = popups.borrow_mut().remove(&select_id) {
            if !cancelled {
                select.select(indices);
                select.submit();
            }
        }
    });
}

static NEXT_FILE_PICKER_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// `<input type=file>` pickers awaiting a selection. Like the other `!Send` embedder controls
    /// the `FilePicker` is parked on the servo thread; ACE (or the app's file-selector handler)
    /// reports the chosen paths through the value callback, routed back as an `Action`.
    static FILE_PICKERS: RefCell<HashMap<u64, FilePicker>> = RefCell::new(HashMap::new());
}

/// Resolve a parked file picker. On a selection, set the chosen paths and submit; otherwise
/// dismiss it (leaving the `<input>` unchanged).
fn resolve_file_picker(picker_id: u64, paths: Vec<String>, cancelled: bool) {
    FILE_PICKERS.with(|pickers| {
        if let Some(mut picker) = pickers.borrow_mut().remove(&picker_id) {
            if cancelled || paths.is_empty() {
                picker.dismiss();
            } else {
                let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
                picker.select(&paths);
                picker.submit();
            }
        }
    });
}

static NEXT_PERMISSION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Permission prompts (geolocation, camera/microphone) awaiting a decision. Like the other
    /// `!Send` embedder requests, the `PermissionRequest` is parked on the servo thread; ACE (or
    /// the app's permission handler) reports the decision through the geolocation callback /
    /// access-request object, routed back as an `Action`.
    static PERMISSION_REQUESTS: RefCell<HashMap<u64, PermissionRequest>> =
        RefCell::new(HashMap::new());
}

fn resolve_parked_permission(request_id: u64, allow: bool) {
    PERMISSION_REQUESTS.with(|requests| {
        if let Some(request) = requests.borrow_mut().remove(&request_id) {
            if allow {
                request.allow();
            } else {
                request.deny();
            }
        }
    });
}

static NEXT_AUTH_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// HTTP-auth requests awaiting credentials. Dropping a parked request responds "no
    /// credentials" (the load proceeds to the error/401 page), which is also the cancel path.
    static AUTH_REQUESTS: RefCell<HashMap<u64, AuthenticationRequest>> =
        RefCell::new(HashMap::new());
}

fn resolve_parked_http_auth(request_id: u64, confirmed: bool, username: String, password: String) {
    AUTH_REQUESTS.with(|requests| {
        if let Some(request) = requests.borrow_mut().remove(&request_id) {
            if confirmed {
                request.authenticate(username, password);
            }
        }
    });
}

/// Resolve a parked JS dialog with the user's response and unblock the page's script. A prompt
/// carries the entered text on confirm; everything else confirms or cancels.
fn resolve_parked_dialog(dialog_id: u64, confirmed: bool, value: String) {
    JS_DIALOGS.with(|dialogs| {
        let Some(dialog) = dialogs.borrow_mut().remove(&dialog_id) else {
            return;
        };
        match dialog {
            SimpleDialog::Prompt(mut prompt) if confirmed => {
                prompt.set_current_value(&value);
                prompt.confirm();
            },
            dialog if confirmed => dialog.confirm(),
            dialog => dialog.dismiss(),
        }
    });
}

/// Wrap a bridge-call body so a Rust panic is logged and swallowed rather than unwinding across
/// the C++ boundary (which cxx turns into an abort).
fn guard<T: Default>(name: &str, f: impl FnOnce() -> T) -> T {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            error!("[arkweb] panic caught in bridge fn `{name}`");
            T::default()
        },
    }
}

fn send(action: Action) {
    if let Some(tx) = SERVO_CHANNEL.get() {
        let _ = tx.send(action);
    } else {
        error!("[arkweb] bridge call before InitializeWebEngine");
    }
}

fn with_sync<T: Default>(id: u32, f: impl FnOnce(&Arc<SyncState>) -> T) -> T {
    match SYNC_STATES.lock().unwrap().get(&id) {
        Some(sync) => f(sync),
        None => T::default(),
    }
}

// ---- Servo thread ----

/// Waker that nudges the servo thread to `spin_event_loop`.
#[derive(Clone)]
struct ArkWaker {
    chan: Sender<Action>,
}

impl EventLoopWaker for ArkWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let _ = self.chan.send(Action::WakeUp);
    }
}

/// A [`RefreshDriver`] backed by the OHOS display vsync. One is created per built [`WebView`] and
/// owns that webview's `OH_NativeVSync` handle, so destroying the webview drops the handle and the
/// vsync subscription with it — no callbacks fire once a webview is gone. Callbacks are requested
/// on demand (only when Servo observes the next frame and none is already pending), so an idle page
/// does not keep the display awake either.
struct VsyncRefreshDriver {
    /// The webview this driver belongs to, smuggled through the vsync callback data so [`on_vsync_cb`]
    /// can route the notification back here.
    id: u32,
    start_frame_callbacks: RefCell<Vec<Box<dyn Fn() + Send>>>,
    native_vsync: NativeVsync,
}

impl VsyncRefreshDriver {
    fn new(id: u32) -> Option<Rc<Self>> {
        let native_vsync = match NativeVsync::new(&format!("ServoArkWeb-{id}")) {
            Ok(native_vsync) => native_vsync,
            Err(error) => {
                error!("[arkweb] failed to create NativeVsync for id={id}: {error:?}");
                return None;
            },
        };
        Some(Rc::new(Self {
            id,
            start_frame_callbacks: RefCell::new(Vec::new()),
            native_vsync,
        }))
    }

    /// Run every frame-start callback queued since the last vsync. Called on the servo thread when
    /// an [`Action::Vsync`] for this webview arrives.
    fn notify_vsync(&self) {
        let callbacks: Vec<_> = self.start_frame_callbacks.borrow_mut().drain(..).collect();
        for callback in callbacks {
            callback();
        }
    }

    /// Ask the OHOS framework to invoke [`on_vsync_cb`] once on the next vsync.
    fn request_callback(&self) {
        // SAFETY: `on_vsync_cb` has static lifetime, and the callback data is the webview id passed
        // as an integer (never dereferenced), so it stays valid even if this driver is dropped
        // before the callback fires.
        if let Err(error) = unsafe {
            self.native_vsync
                .request_raw_callback(Some(on_vsync_cb), self.id as usize as *mut c_void)
        } {
            error!(
                "[arkweb] failed to request vsync callback for id={}: {error:?}",
                self.id
            );
        }
    }
}

impl RefreshDriver for VsyncRefreshDriver {
    fn observe_next_frame(&self, start_frame_callback: Box<dyn Fn() + Send + 'static>) {
        // Only request a vsync callback when the queue was empty; otherwise one is already pending
        // for this frame.
        let was_empty = {
            let mut callbacks = self.start_frame_callbacks.borrow_mut();
            let was_empty = callbacks.is_empty();
            callbacks.push(start_frame_callback);
            was_empty
        };
        if was_empty {
            self.request_callback();
        }
    }
}

/// Vsync callback. Runs on the OHOS framework's vsync helper thread, so it only routes the signal
/// to the servo thread; `data` is the webview id (see [`VsyncRefreshDriver::request_callback`]).
unsafe extern "C" fn on_vsync_cb(_timestamp: c_longlong, data: *mut c_void) {
    send(Action::Vsync {
        id: data as usize as u32,
    });
}

/// The Servo `WebView`, built lazily once a real size is known. The rendering context is held by
/// the painter and the delegate (which paints through it), so it is not kept here separately.
struct BuiltWebView {
    webview: WebView,
    /// Owns the `OH_NativeVSync` handle; dropped (unsubscribing) when this webview is destroyed.
    refresh_driver: Rc<VsyncRefreshDriver>,
}

struct WebViewEntry {
    window_handle: usize,
    client: SharedPtr<WebViewClient>,
    sync: Arc<SyncState>,
    /// The most recent size ACE reported. ACE creates the NWeb at a 1x1 placeholder before layout
    /// and issues one real `Resize` afterwards; surfman must create its EGL surface at the real
    /// size (creating at 1x1 then resizing the producer surface makes WebRender OOM), so the
    /// WebView is not built until this is non-degenerate — mirroring how servoshell only creates a
    /// WebView once a real window size is available.
    size: PhysicalSize<u32>,
    /// A URL requested before the WebView existed / its browsing context was registered. Held here
    /// and flushed by [`ServoThread::flush_pending_loads`] once the WebView is built and ready.
    pending_url: Option<Url>,
    /// `None` until the first real-sized `Resize` builds the WebView.
    built: Option<BuiltWebView>,
}

struct ServoThread {
    servo: Servo,
    webviews: HashMap<u32, WebViewEntry>,
}

/// Where the HTTP cache lives: under `web/` in the application's cache directory,
/// next to ArkWeb's own data. The system's cache trimming spares that directory,
/// and Servo stands in for the system webview here. `--user-data-dir` is the
/// application's base directory, outside `cacheDir`.
fn http_cache_dir() -> PathBuf {
    application_cache_dir()
        .unwrap_or_else(|| PathBuf::from("/data/storage/el2/base/cache"))
        .join("web")
        .join("servo")
        .join("http-cache")
}

/// The application's cache directory, as its application context reports it.
#[allow(unsafe_code)]
fn application_cache_dir() -> Option<PathBuf> {
    const BUFFER_SIZE: i32 = 256;
    let mut buffer: Vec<u8> = Vec::with_capacity(BUFFER_SIZE as usize);
    let mut written = 0;
    // SAFETY: the getter writes at most `BUFFER_SIZE` bytes to the buffer and the length it
    // wrote to `written`, which is clamped to the buffer anyway.
    unsafe {
        application_context::OH_AbilityRuntime_ApplicationContextGetCacheDir(
            buffer.as_mut_ptr().cast(),
            BUFFER_SIZE,
            &mut written,
        )
        .ok()?;
        buffer.set_len(written.clamp(0, BUFFER_SIZE) as usize);
    }
    String::from_utf8(buffer).ok().map(PathBuf::from)
}

impl ServoThread {
    /// Build the Servo engine. This is the expensive step (`Servo::new` spins up the constellation,
    /// networking, JS and GPU machinery), split out of [`Self::run`] so a `lazy` LibraryLoaded can
    /// defer it until a webview is actually needed.
    fn build(waker_chan: Sender<Action>, config_dir: PathBuf, proxy: String) -> ServoThread {
        // Install the crypto provider Servo's rustls-based networking requires for TLS.
        if rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .is_err()
        {
            info!("[arkweb] rustls crypto provider already installed");
        }
        let waker = Box::new(ArkWaker { chan: waker_chan });
        // `config_dir` must be set: the OHOS font cache unwraps `opts::get().config_dir`
        // (fonts/platform/freetype/ohos/font_cache.rs) when Servo initializes.
        let opts = Opts {
            // Without this the store falls back to memory only, which is the opposite
            // of what a webview embedded in someone else's application wants.
            http_cache_dir: Some(http_cache_dir()),
            code_cache_dir: Some(http_cache_dir().with_file_name("code-cache")),
            config_dir: Some(config_dir),
            ..Default::default()
        };
        // Route networking through an HTTP(S) proxy when one is configured (dev/testing aid; the
        // device typically has no direct route, so an `hdc rport` reverse-forward to a host proxy
        // is used). Both schemes go through the same CONNECT-capable proxy.
        let mut preferences = Preferences {
            // Expose the async Clipboard API (`navigator.clipboard`) to web content; it is
            // off by default in Servo. Backed by the OHOS system pasteboard via the clipboard
            // delegate. (`ClipboardEvent`/`execCommand` copy-paste is already enabled by default.)
            dom_async_clipboard_enabled: true,
            // Expose `navigator.geolocation` so the ArkWeb geolocation permission flow
            // (onGeolocationShow) is reachable; off by default in Servo.
            dom_geolocation_enabled: true,
            ..Default::default()
        };
        // Route networking through an HTTP(S) proxy when one is configured (dev/testing aid; the
        // device typically has no direct route, so an `hdc rport` reverse-forward to a host proxy
        // is used). Both schemes go through the same CONNECT-capable proxy.
        if !proxy.is_empty() {
            info!("[arkweb] using network proxy {proxy}");
            preferences.network_http_proxy_uri = proxy.clone();
            preferences.network_https_proxy_uri = proxy;
        }
        let servo = ServoBuilder::default()
            .opts(opts)
            .event_loop_waker(waker)
            .preferences(preferences)
            .build();
        ServoThread {
            servo,
            webviews: HashMap::new(),
        }
    }

    fn run(
        rx: Receiver<Action>,
        waker_chan: Sender<Action>,
        config_dir: PathBuf,
        proxy: String,
        lazy: bool,
    ) {
        // On a `lazy` (preload/prewarm) load, defer `Servo::new` until the first action arrives —
        // i.e. until a webview is actually created or a bridge call needs the engine — so a
        // preload-only process that never uses a webview pays nothing. `WakeUp`/`Vsync` can only be
        // produced once the engine exists, so the first action here is always one that needs it.
        let mut params = Some((waker_chan, config_dir, proxy));
        let mut thread: Option<ServoThread> = if lazy {
            info!("[arkweb] lazy load: deferring Servo::new until first use");
            None
        } else {
            let (waker_chan, config_dir, proxy) = params.take().expect("params present");
            Some(ServoThread::build(waker_chan, config_dir, proxy))
        };
        while let Ok(action) = rx.recv() {
            if thread.is_none() {
                let (waker_chan, config_dir, proxy) = params.take().expect("params present");
                info!("[arkweb] building Servo on first use (deferred lazy init)");
                thread = Some(ServoThread::build(waker_chan, config_dir, proxy));
            }
            let thread = thread.as_mut().expect("built above");
            thread.handle(action);
            thread.servo.spin_event_loop();
            thread.flush_pending_loads();
        }
        info!("[arkweb] servo-main thread exiting");
    }

    fn handle(&mut self, action: Action) {
        match action {
            Action::WakeUp => {},
            Action::Vsync { id } => {
                // Run the queued frame-start callbacks for this webview; the ensuing
                // `spin_event_loop` (in `run`) produces and presents the frame.
                if let Some(built) = self
                    .webviews
                    .get(&id)
                    .and_then(|entry| entry.built.as_ref())
                {
                    built.refresh_driver.notify_vsync();
                }
            },
            Action::CreateWebView {
                id,
                window_handle,
                width,
                height,
                client,
                sync,
                ack,
            } => {
                self.create_webview(id, window_handle, width, height, client, sync);
                let _ = ack.send(());
            },
            Action::DestroyWebView { id, ack } => {
                if let Some(entry) = self.webviews.remove(&id) {
                    // Drop the WebView + rendering context first (releases the EGL surface bound to
                    // the native window), then release the native window obtained from
                    // CreateNativeWindowFromSurface, which is otherwise leaked on every close.
                    let window_handle = entry.window_handle;
                    drop(entry);
                    crate::bridge::ffi_arkweb::destroy_native_window(window_handle);
                }
                SYNC_STATES.lock().unwrap().remove(&id);
                let _ = ack.send(());
            },
            Action::LoadUrl { id, url } => match Url::parse(&url) {
                Ok(url) => {
                    if let Some(entry) = self.webviews.get_mut(&id) {
                        // Defer the actual load until the WebView is registered (see below).
                        entry.pending_url = Some(url);
                    }
                },
                Err(error) => error!("[arkweb] load_url id={id}: invalid url {url:?}: {error}"),
            },
            Action::Reload(id) => self.with_webview(id, |wv| wv.reload()),
            Action::GoBack(id) => self.with_webview(id, |wv| {
                wv.go_back(1);
            }),
            Action::GoForward(id) => self.with_webview(id, |wv| {
                wv.go_forward(1);
            }),
            Action::GoBackOrForward { id, step } => self.with_webview(id, |wv| {
                if step < 0 {
                    wv.go_back(step.unsigned_abs() as usize);
                } else if step > 0 {
                    wv.go_forward(step as usize);
                }
            }),
            Action::Resize { id, width, height } => {
                info!("[arkweb] resize id={id} {width}x{height}");
                let size = PhysicalSize::new(width.max(1), height.max(1));
                let already_built = match self.webviews.get_mut(&id) {
                    Some(entry) => {
                        entry.size = size;
                        match &entry.built {
                            Some(built) => {
                                crate::bridge::ffi_arkweb::set_native_window_buffer_geometry(
                                    entry.window_handle,
                                    size.width,
                                    size.height,
                                );
                                // `WebView::resize` resizes the shared rendering context itself (via
                                // the painter) *and* issues the WebRender document-view + display-list
                                // update that schedules the repaint. Do not resize the context
                                // directly first: the painter early-returns when the context is
                                // already at the target size, which skips that repaint and leaves the
                                // stale frame until the next unrelated event (e.g. a tap) — most
                                // visibly a half-height page after the soft keyboard closes. Buffer
                                // geometry is still set above, before the surfman resize `resize()`
                                // performs.
                                built.webview.resize(size);
                                true
                            },
                            None => false,
                        }
                    },
                    None => true,
                };
                if !already_built {
                    self.ensure_built(id);
                }
            },
            Action::SetThrottled { id, throttled } => {
                // Observability marker for the on-device throttle tests (test_throttle.py).
                info!("[arkweb] set_throttled id={id} {throttled}");
                // A paused or occluded web component is not visible. A hidden WebView is
                // not painted and its animations and timers are throttled.
                self.with_webview(id, |wv| if throttled { wv.hide() } else { wv.show() })
            },
            Action::ApplicationBackgrounded(done) => {
                // A backgrounded application can be killed without further notice,
                // so give the networking layer a chance to persist first.
                info!("[arkweb] application_backgrounded");
                self.servo
                    .network_manager()
                    .notify_application_backgrounded();
                let _ = done.send(());
            },
            Action::Touch {
                id,
                kind,
                x,
                y,
                pointer_id,
            } => {
                let event_type = match kind {
                    0 => TouchEventType::Down,
                    1 => TouchEventType::Move,
                    2 => TouchEventType::Up,
                    _ => TouchEventType::Cancel,
                };
                self.with_webview(id, |wv| {
                    wv.notify_input_event(InputEvent::Touch(TouchEvent::new(
                        event_type,
                        TouchId(pointer_id),
                        DevicePoint::new(x, y).into(),
                        TouchPointerType::Touch,
                    )));
                });
            },
            Action::Scroll { id, dx, dy } => {
                // ACE's ScrollBy/ScrollTo carry no anchor; scroll about the viewport centre.
                // Touch-drag scrolling does not use this path — Servo derives it from the touch
                // event sequence itself.
                if let Some(entry) = self.webviews.get(&id) {
                    if let Some(built) = entry.built.as_ref() {
                        let point = DevicePoint::new(
                            entry.size.width as f32 / 2.0,
                            entry.size.height as f32 / 2.0,
                        )
                        .into();
                        built.webview.notify_scroll_event(
                            Scroll::Delta(DeviceVector2D::new(dx, dy).into()),
                            point,
                        );
                    }
                }
            },
            Action::PageScroll { id, up, to_edge } => {
                if let Some(entry) = self.webviews.get(&id) {
                    if let Some(built) = entry.built.as_ref() {
                        let height = entry.size.height as f32;
                        let scroll = match (up, to_edge) {
                            (true, true) => Scroll::Start,
                            (false, true) => Scroll::End,
                            (up, false) => {
                                let dy = if up { -height } else { height };
                                Scroll::Delta(DeviceVector2D::new(0.0, dy).into())
                            },
                        };
                        let point =
                            DevicePoint::new(entry.size.width as f32 / 2.0, height / 2.0).into();
                        built.webview.notify_scroll_event(scroll, point);
                    }
                }
            },
            Action::MediaSessionAction { id, action } => self.with_webview(id, |wv| {
                let action = match action {
                    0 => MediaSessionActionType::Play,
                    1 => MediaSessionActionType::Pause,
                    2 => MediaSessionActionType::Stop,
                    other => {
                        error!("[arkweb] unknown media session action {other}");
                        return;
                    },
                };
                wv.notify_media_session_action_event(action);
            }),
            Action::Focus(id) => self.focus_webview(id),
            Action::SetPageZoom { id, zoom } => self.with_webview(id, |wv| wv.set_page_zoom(zoom)),
            Action::EvaluateJavaScript { id, code } => self.with_webview(id, |wv| {
                // Fire-and-forget variant (ArkTS `runJavaScript` without a result callback).
                wv.evaluate_javascript(code, |result| {
                    if let Err(error) = result {
                        error!("[arkweb] evaluate_javascript failed: {error:?}");
                    }
                });
            }),
            Action::EvaluateJavaScriptWithCallback { id, eval_id, code } => {
                let webview = self
                    .webviews
                    .get(&id)
                    .and_then(|entry| entry.built.as_ref())
                    .map(|built| built.webview.clone());
                match webview {
                    Some(webview) => webview.evaluate_javascript(code, move |result| {
                        let (value, success) = match result {
                            Ok(value) => (js_value_to_string(&value), true),
                            Err(error) => (format!("{error:?}"), false),
                        };
                        cxx::let_cxx_string!(value = &value);
                        crate::bridge::ffi_arkweb::deliver_js_result(eval_id, &value, success);
                    }),
                    // No live WebView: still release the parked C++ callback.
                    None => {
                        cxx::let_cxx_string!(value = "");
                        crate::bridge::ffi_arkweb::deliver_js_result(eval_id, &value, false);
                    },
                }
            },
            Action::Key { id, key, state } => self.with_webview(id, |wv| {
                wv.notify_input_event(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
                    state, key,
                )));
            }),
            Action::ImeInsertText { id, text } => self.ime_insert_text(id, text),
            Action::ImeDeleteForward { id, len } => {
                self.with_webview(id, |wv| ime_press_named(wv, NamedKey::Delete, len));
            },
            Action::ImeDeleteBackward { id, len } => {
                self.with_webview(id, |wv| ime_press_named(wv, NamedKey::Backspace, len));
            },
            Action::ImeSendEnter { id } => {
                self.with_webview(id, |wv| ime_press_named(wv, NamedKey::Enter, 1));
            },
            Action::ResolveJsDialog {
                dialog_id,
                confirmed,
                value,
            } => resolve_parked_dialog(dialog_id, confirmed, value),
            Action::ResolveSelectPopup {
                select_id,
                indices,
                cancelled,
            } => resolve_select_popup(select_id, indices, cancelled),
            Action::ResolveFilePicker {
                picker_id,
                paths,
                cancelled,
            } => resolve_file_picker(picker_id, paths, cancelled),
            Action::ResolvePermission { request_id, allow } => {
                resolve_parked_permission(request_id, allow)
            },
            Action::ResolveHttpAuth {
                request_id,
                confirmed,
                username,
                password,
            } => resolve_parked_http_auth(request_id, confirmed, username, password),
            Action::GetCookie {
                url,
                include_http_only,
                ack,
            } => {
                // ArkWeb's `fetchCookieSync` expects a `name=value; name2=value2` string. The
                // non-HTTP source excludes HttpOnly cookies (as `document.cookie` does).
                let source = if include_http_only {
                    CookieSource::HTTP
                } else {
                    CookieSource::NonHTTP
                };
                let cookies = match Url::parse(&url) {
                    Ok(url) => self.servo.site_data_manager().cookies_for_url(url, source),
                    Err(error) => {
                        error!("[arkweb] get_cookie: invalid url {url:?}: {error}");
                        Vec::new()
                    },
                };
                let joined = cookies
                    .iter()
                    .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
                    .collect::<Vec<_>>()
                    .join("; ");
                let _ = ack.send(joined);
            },
            Action::SetCookie { url, value, ack } => {
                let ok = match (Url::parse(&url), Cookie::parse(value.clone())) {
                    (Ok(url), Ok(cookie)) => {
                        self.servo.site_data_manager().set_cookie_for_url(
                            url,
                            cookie.into_owned(),
                            None,
                        );
                        true
                    },
                    (Err(error), _) => {
                        error!("[arkweb] set_cookie: invalid url {url:?}: {error}");
                        false
                    },
                    (_, Err(error)) => {
                        error!("[arkweb] set_cookie: invalid cookie {value:?}: {error}");
                        false
                    },
                };
                let _ = ack.send(ok);
            },
            Action::ClearCookies { ack } => {
                self.servo.site_data_manager().clear_cookies(None);
                let _ = ack.send(());
            },
        }
    }

    /// Give system focus to the WebView `id` and take it from all others, so that, as with
    /// servoshell's windows, at most one WebView has system focus.
    fn focus_webview(&self, id: u32) {
        for (other_id, entry) in &self.webviews {
            if let Some(built) = &entry.built {
                built.webview.set_focused(*other_id == id);
            }
        }
    }

    fn with_webview(&self, id: u32, f: impl FnOnce(&WebView)) {
        if let Some(built) = self
            .webviews
            .get(&id)
            .and_then(|entry| entry.built.as_ref())
        {
            f(&built.webview);
        }
    }

    /// Deliver soft-keyboard-committed text to the focused editable, mirroring servoshell's OHOS
    /// port: bracket the composed text with `Process` key events so Servo treats it as IME input
    /// rather than synthetic key presses.
    fn ime_insert_text(&self, id: u32, text: String) {
        // On OHOS the IME sometimes emits a trailing empty commit; ignore it.
        if text.is_empty() {
            return;
        }
        self.with_webview(id, |wv| {
            wv.notify_input_event(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
                KeyState::Down,
                Key::Named(NamedKey::Process),
            )));
            // Servo inserts the text of a composition update; the end event only finishes it.
            wv.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
                state: CompositionState::Update,
                data: text.clone(),
            })));
            wv.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
                state: CompositionState::End,
                data: text,
            })));
            wv.notify_input_event(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
                KeyState::Up,
                Key::Named(NamedKey::Process),
            )));
        });
    }

    /// Load any URL that was requested before its WebView existed or its browsing context was
    /// registered. A WebView is ready once the constellation has registered it, observable as
    /// `url()` becoming `Some`. Retried after every event-loop turn, so the constellation's own
    /// wakeups drive it.
    fn flush_pending_loads(&mut self) {
        for entry in self.webviews.values_mut() {
            let ready = entry
                .built
                .as_ref()
                .is_some_and(|built| built.webview.url().is_some());
            if ready && entry.pending_url.is_some() {
                let url = entry.pending_url.take().expect("checked is_some");
                info!("[arkweb] flushing pending load: {url}");
                if let Some(built) = &entry.built {
                    built.webview.load(url);
                }
            }
        }
    }

    /// Build the WebView + surfman rendering context once a real (non-1x1) size is known. No-op if
    /// already built or still at the 1x1 placeholder. See [`WebViewEntry::size`].
    fn ensure_built(&mut self, id: u32) {
        let (window_handle, size, client, sync) = match self.webviews.get(&id) {
            Some(entry)
                if entry.built.is_none() && entry.size.width > 1 && entry.size.height > 1 =>
            {
                (
                    entry.window_handle,
                    entry.size,
                    entry.client.clone(),
                    entry.sync.clone(),
                )
            },
            _ => return,
        };

        let Some(native_window) = NonNull::new(window_handle as *mut c_void) else {
            error!("[arkweb] build webview id={id}: null OHNativeWindow");
            return;
        };
        let raw_window = RawWindowHandle::OhosNdk(OhosNdkWindowHandle::new(native_window));
        let raw_display = RawDisplayHandle::Ohos(OhosDisplayHandle::new());
        // SAFETY: the OHNativeWindow / display remain valid until the destroy rendezvous.
        let window = unsafe { WindowHandle::borrow_raw(raw_window) };
        let display = unsafe { DisplayHandle::borrow_raw(raw_display) };

        // surfman does not set the native window's buffer geometry; ACE's producer surface has
        // none, so set it before creating the EGL surface or WebRender OOMs on the mismatch.
        crate::bridge::ffi_arkweb::set_native_window_buffer_geometry(
            window_handle,
            size.width,
            size.height,
        );
        // Drive presentation from the display vsync. The driver owns its `OH_NativeVSync` handle, so
        // the subscription is released when this webview (and thus `BuiltWebView`) is dropped.
        let Some(refresh_driver) = VsyncRefreshDriver::new(id) else {
            return;
        };
        let rendering_context = match WindowRenderingContext::new_with_refresh_driver(
            display,
            window,
            size,
            refresh_driver.clone(),
        ) {
            Ok(context) => Rc::new(context),
            Err(error) => {
                error!("[arkweb] build webview id={id}: rendering context: {error:?}");
                return;
            },
        };

        let delegate = Rc::new(ArkWebViewDelegate {
            id,
            sync,
            client,
            rendering_context: rendering_context.clone(),
            ime_proxy: RefCell::new(None),
            visible_input_methods: RefCell::new(Vec::new()),
        });
        let webview = WebViewBuilder::new(&self.servo, rendering_context.clone())
            .delegate(delegate)
            .build();
        webview.show();

        if let Some(entry) = self.webviews.get_mut(&id) {
            entry.built = Some(BuiltWebView {
                webview,
                refresh_driver,
            });
        }
        // A new WebView takes system focus, as `WebView::focus` gave it before.
        self.focus_webview(id);
        info!(
            "[arkweb] built webview id={id} at {}x{}",
            size.width, size.height
        );
    }

    fn create_webview(
        &mut self,
        id: u32,
        window_handle: usize,
        width: u32,
        height: u32,
        client: SendClient,
        sync: Arc<SyncState>,
    ) {
        // Register the WebView's parameters but defer building it: ACE creates the NWeb at a 1x1
        // placeholder before layout, and surfman must create its EGL surface at the real size.
        // The build happens in `ensure_built` on the first non-degenerate `Resize`.
        let size = PhysicalSize::new(width.max(1), height.max(1));
        self.webviews.insert(
            id,
            WebViewEntry {
                window_handle,
                client: client.0,
                sync,
                size,
                pending_url: None,
                built: None,
            },
        );
        info!(
            "[arkweb] register webview id={id} window={window_handle:#x} {width}x{height} (build deferred)"
        );
        // Build immediately if ACE already gave a real size (otherwise wait for the first Resize).
        self.ensure_built(id);
    }
}

/// Per-webview delegate: mirrors Servo notifications into the [`SyncState`] cache and the C++
/// [`WebViewClient`] sink. Invoked on the servo thread (documented MVP constraint).
struct ArkWebViewDelegate {
    id: u32,
    sync: Arc<SyncState>,
    client: SharedPtr<WebViewClient>,
    rendering_context: Rc<WindowRenderingContext>,
    /// The live OHOS IME connection while an editable is focused; attaching it shows the soft
    /// keyboard, dropping it detaches and hides it. `!Send`, but the delegate only ever runs on the
    /// servo thread.
    ime_proxy: RefCell<Option<ImeProxy>>,
    /// Ids of the input-method controls Servo currently considers visible. `hide_embedder_control`
    /// only tears the IME down when the matching control is dismissed (other controls also arrive
    /// through the same callbacks).
    visible_input_methods: RefCell<Vec<EmbedderControlId>>,
}

impl ArkWebViewDelegate {
    /// Attach the OHOS IME for a newly focused editable element (shows the soft keyboard). The
    /// text-editor proxy forwards the IME's insert/delete/enter callbacks back to the servo thread
    /// as [`Action`]s keyed by this webview id.
    fn on_ime_show(&self, control: &InputMethodControl) {
        let mut ime_proxy = self.ime_proxy.borrow_mut();
        if ime_proxy.is_none() {
            let options = convert_ime_options(control.input_method_type(), control.multiline());
            let text_config = ohos_ime::TextConfigBuilder::new()
                .input_type(options.input_type)
                .enterkey_type(options.enterkey_type)
                .build();
            let editor = match RawTextEditorProxy::new(Box::new(ServoIme {
                id: self.id,
                text_config,
            })) {
                Ok(editor) => editor,
                Err(error) => {
                    error!("[arkweb] IME: create text editor proxy failed: {error:?}");
                    return;
                },
            };
            match ImeProxy::new(editor, AttachOptions::new(true)) {
                Ok(proxy) => *ime_proxy = Some(proxy),
                Err(error) => {
                    error!("[arkweb] IME: attach failed: {error:?}");
                    return;
                },
            }
        }
        if let Some(proxy) = ime_proxy.as_ref() {
            if proxy.show_keyboard().is_err() {
                error!("[arkweb] IME: show keyboard failed");
            }
        }
        self.sync.ime_active.store(true, Ordering::Relaxed);
        // Let ACE track the focus text field so its back button closes the keyboard.
        if let Some(client) = self.client.as_ref() {
            client.update_text_field_status(true, true);
        }
    }

    /// Detach the OHOS IME (hides the soft keyboard) when the editable is blurred.
    fn on_ime_hide(&self) {
        self.sync.ime_active.store(false, Ordering::Relaxed);
        if let Some(proxy) = self.ime_proxy.take() {
            if proxy.hide_keyboard().is_err() {
                error!("[arkweb] IME: hide keyboard failed");
            }
            // Dropping the proxy detaches the InputMethodController.
        }
        if let Some(client) = self.client.as_ref() {
            client.update_text_field_status(false, false);
        }
    }
}

impl WebViewDelegate for ArkWebViewDelegate {
    fn notify_url_changed(&self, _webview: WebView, url: Url) {
        *self.sync.url.lock().unwrap() = url.to_string();
        if let Some(client) = self.client.as_ref() {
            cxx::let_cxx_string!(url = url.as_str());
            client.on_url_changed(&url);
        }
    }

    fn notify_page_title_changed(&self, _webview: WebView, title: Option<String>) {
        let title = title.unwrap_or_default();
        *self.sync.title.lock().unwrap() = title.clone();
        if let Some(client) = self.client.as_ref() {
            cxx::let_cxx_string!(title = &title);
            client.on_title_changed(&title);
        }
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        // Servo reports load status as three discrete stages, not a percentage; approximate the
        // 0-100 progress ArkWeb's OnLoadingProgress expects from those stages so the ArkTS
        // onProgressChange handler (and any progress bar) advances.
        let progress = match status {
            LoadStatus::Started => 10,
            LoadStatus::HeadParsed => 60,
            LoadStatus::Complete | LoadStatus::Stopped => 100,
        };
        self.sync.progress.store(progress, Ordering::Relaxed);
        let Some(client) = self.client.as_ref() else {
            return;
        };
        client.on_progress(progress);
        let url = webview.url().map(|url| url.to_string()).unwrap_or_default();
        cxx::let_cxx_string!(url = &url);
        match status {
            LoadStatus::Started => client.on_load_started(&url),
            // A stopped load ends like a finished one, as a WebView reports for `stop()`.
            LoadStatus::Complete | LoadStatus::Stopped => client.on_load_finished(&url, 200),
            LoadStatus::HeadParsed => {},
        }
    }

    fn show_console_message(&self, _webview: WebView, level: ConsoleLogLevel, message: String) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        // Map to NWebConsoleLog::NWebConsoleLogLevel { DEBUG=1, INFO, WARNING, ERROR, UNKNOWN }.
        let nweb_level = match level {
            ConsoleLogLevel::Debug | ConsoleLogLevel::Trace | ConsoleLogLevel::Dir => 1,
            ConsoleLogLevel::Log | ConsoleLogLevel::Info | ConsoleLogLevel::Table => 2,
            ConsoleLogLevel::Warn => 3,
            ConsoleLogLevel::Error => 4,
        };
        // Servo does not surface the source location with the message; ACE tolerates empty/0.
        cxx::let_cxx_string!(msg = &message);
        cxx::let_cxx_string!(source = "");
        client.on_console_message(nweb_level, &msg, 0, &source);
    }

    fn notify_crashed(&self, webview: WebView, reason: String, _backtrace: Option<String>) {
        // Servo has no per-load network-error callback; a webview/renderer crash is the one failure
        // it does surface, so report it to ACE's page-load-error handler.
        if let Some(client) = self.client.as_ref() {
            let url = webview.url().map(|url| url.to_string()).unwrap_or_default();
            cxx::let_cxx_string!(desc = &reason);
            cxx::let_cxx_string!(url = &url);
            client.on_load_error(-1, &desc, &url);
        }
    }

    fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, current: usize) {
        let can_back = current > 0;
        let can_fwd = current + 1 < entries.len();
        self.sync.can_back.store(can_back, Ordering::Relaxed);
        self.sync.can_fwd.store(can_fwd, Ordering::Relaxed);
        if let Some(client) = self.client.as_ref() {
            client.on_history_changed(can_back, can_fwd);
        }
    }

    fn request_permission(&self, webview: WebView, request: PermissionRequest) {
        // ArkWeb splits permission prompts: geolocation goes through the dedicated
        // onGeolocationShow event, camera/microphone through onPermissionRequest (an
        // NWebAccessRequest resource bitmask). Other features have no ArkWeb prompt; dropping
        // the request sends Servo's default response.
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let feature = request.feature();
        let origin = webview
            .url()
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default();
        let request_id = NEXT_PERMISSION_ID.fetch_add(1, Ordering::Relaxed);
        cxx::let_cxx_string!(origin_cxx = &origin);
        let shown = match feature {
            PermissionFeature::Geolocation => {
                PERMISSION_REQUESTS.with(|r| r.borrow_mut().insert(request_id, request));
                client.show_geolocation_permission(request_id, &origin_cxx)
            },
            PermissionFeature::Camera | PermissionFeature::Microphone => {
                let resources = if matches!(feature, PermissionFeature::Camera) {
                    1 << 1
                } else {
                    1 << 2
                };
                PERMISSION_REQUESTS.with(|r| r.borrow_mut().insert(request_id, request));
                client.show_permission_request(request_id, &origin_cxx, resources)
            },
            feature => {
                info!("[arkweb] no ArkWeb prompt for permission {feature:?}; default response");
                return;
            },
        };
        if !shown {
            resolve_parked_permission(request_id, false);
        }
    }

    fn request_authentication(&self, _webview: WebView, request: AuthenticationRequest) {
        // Dropping the request responds "no credentials", so bailing out (no client / no ArkTS
        // handler) lets the load continue to the 401 page rather than hanging.
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let host = request.url().host_str().unwrap_or_default().to_owned();
        let request_id = NEXT_AUTH_ID.fetch_add(1, Ordering::Relaxed);
        AUTH_REQUESTS.with(|r| r.borrow_mut().insert(request_id, request));
        cxx::let_cxx_string!(host_cxx = &host);
        // Servo does not surface the authentication realm (or proxy-ness) to the embedder.
        cxx::let_cxx_string!(realm_cxx = "");
        if !client.show_http_auth_request(request_id, &host_cxx, &realm_cxx) {
            resolve_parked_http_auth(request_id, false, String::new(), String::new());
        }
    }

    fn notify_media_session_event(&self, _webview: WebView, event: MediaSessionEvent) {
        if let MediaSessionEvent::PlaybackStateChange(state) = event {
            // Servo's MediaSessionPlaybackState is 1-based (None_=1); OHOS MediaPlaybackState is
            // 0-based (NONE=0, PLAYING=1, PAUSED=2).
            self.sync
                .playback_state
                .store(state as i32 - 1, Ordering::Relaxed);
        }
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        // ACE creates the NWeb at a 1x1 placeholder and resizes to the real size once laid out.
        // Presenting into a 1x1 surface makes WebRender report OutOfMemory every frame and panic
        // after five, so skip painting until a real size has arrived.
        let size = self.rendering_context.size();
        if size.width <= 1 || size.height <= 1 {
            return;
        }
        if self.rendering_context.make_current().is_ok() {
            webview.paint();
            self.rendering_context.present();
        }
        if let Some(client) = self.client.as_ref() {
            client.on_frame_ready();
        }
    }

    fn show_embedder_control(&self, _webview: WebView, embedder_control: EmbedderControl) {
        let control_id = embedder_control.id();
        match embedder_control {
            // Only raise the soft keyboard when the focus was driven by a user gesture; otherwise
            // dropping the control sends the default response. Servo delivers the typed text back
            // through the IME text-editor proxy, so no further handling of the control is needed.
            EmbedderControl::InputMethod(input_method_control)
                if input_method_control.allow_virtual_keyboard() =>
            {
                self.visible_input_methods.borrow_mut().push(control_id);
                self.on_ime_show(&input_method_control);
            },
            // JS `alert()`/`confirm()`/`prompt()`. Park the (`!Send`) dialog on this thread keyed by
            // an id, ask ACE to show it, and let the result callback resolve it via an `Action`.
            EmbedderControl::SimpleDialog(dialog) => {
                let dialog_id = NEXT_DIALOG_ID.fetch_add(1, Ordering::Relaxed);
                let (kind, default_value) = match &dialog {
                    SimpleDialog::Alert(_) => (0, String::new()),
                    SimpleDialog::Confirm(_) => (1, String::new()),
                    SimpleDialog::Prompt(prompt) => (2, prompt.current_value().to_owned()),
                };
                let message = dialog.message().to_owned();
                JS_DIALOGS.with(|dialogs| dialogs.borrow_mut().insert(dialog_id, dialog));
                let handled = match self.client.as_ref() {
                    Some(client) => {
                        cxx::let_cxx_string!(message = &message);
                        cxx::let_cxx_string!(default_value = &default_value);
                        client.show_js_dialog(dialog_id, kind, &message, &default_value)
                    },
                    None => false,
                };
                // No ACE handler: resolve so the page's script is not blocked. `alert()`
                // acknowledges and continues; `confirm()`/`prompt()` are cancelled.
                if !handled {
                    resolve_parked_dialog(dialog_id, kind == 0, String::new());
                }
            },
            // A `<select>` dropdown. ACE renders the option menu itself; we hand it the flattened
            // option labels + the select's on-screen rect, park the (`!Send`) element, and let the
            // popup callback resolve it. Option indices are the flat DOM order, matching servo's ids.
            EmbedderControl::SelectElement(select) => {
                let select_id = NEXT_SELECT_ID.fetch_add(1, Ordering::Relaxed);
                let mut labels: Vec<String> = Vec::new();
                for entry in select.options() {
                    match entry {
                        SelectElementOptionOrOptgroup::Option(option) => {
                            labels.push(option.label.replace('\n', " "));
                        },
                        SelectElementOptionOrOptgroup::Optgroup { options, .. } => {
                            for option in options {
                                labels.push(option.label.replace('\n', " "));
                            }
                        },
                    }
                }
                let selected = select
                    .selected_options()
                    .first()
                    .map(|&index| index as i32)
                    .unwrap_or(-1);
                let multiple = select.allow_select_multiple();
                let rect = select.position();
                let (x, y) = (rect.min.x, rect.min.y);
                let (width, height) = (rect.width(), rect.height());
                SELECT_POPUPS.with(|popups| popups.borrow_mut().insert(select_id, select));
                let handled = match self.client.as_ref() {
                    Some(client) => {
                        cxx::let_cxx_string!(labels = labels.join("\n"));
                        client.show_select_popup(
                            select_id, &labels, selected, multiple, x, y, width, height,
                        )
                    },
                    None => false,
                };
                if !handled {
                    resolve_select_popup(select_id, Vec::new(), true);
                }
            },
            // A `<input type=file>` picker. Hand ACE the accept filters + multiplicity, park the
            // (`!Send`) picker, and let the file-selector value callback resolve it. ACE has no
            // built-in picker UI, so with no app file-selector handler this resolves as dismissed
            // (the `<input>` keeps its previous files).
            EmbedderControl::FilePicker(picker) => {
                let picker_id = NEXT_FILE_PICKER_ID.fetch_add(1, Ordering::Relaxed);
                let accept: Vec<String> = picker
                    .filter_patterns()
                    .iter()
                    .map(|pattern| pattern.0.clone())
                    .collect();
                let multiple = picker.allow_select_multiple();
                FILE_PICKERS.with(|pickers| pickers.borrow_mut().insert(picker_id, picker));
                let handled = match self.client.as_ref() {
                    Some(client) => {
                        cxx::let_cxx_string!(accept = accept.join("\n"));
                        client.show_file_picker(picker_id, &accept, multiple)
                    },
                    None => false,
                };
                // ACE has no built-in file picker, so with no app handler this path is otherwise
                // invisible on screen; log it so the wiring stays observable (and testable).
                info!(
                    "[arkweb] file picker: accept={accept:?} multiple={multiple} handled={handled}"
                );
                if !handled {
                    resolve_file_picker(picker_id, Vec::new(), true);
                }
            },
            // `<input type=color>`: OHOS/ACE exposes no colour-chooser hook (Chromium-based ArkWeb
            // shows the picker inside the engine itself, so there is nothing to delegate to, and no
            // system picker like the file input gets). Resolve immediately with the input's current
            // value — non-blocking, keeps the colour unchanged. A real picker would need a bespoke
            // ArkUI overlay, which belongs in the embedder, not the engine shim.
            EmbedderControl::ColorPicker(picker) => {
                info!("[arkweb] colour picker: no ACE hook, keeping current value");
                picker.submit();
            },
            _ => {},
        }
    }

    fn hide_embedder_control(&self, _webview: WebView, control_id: EmbedderControlId) {
        let mut visible = self.visible_input_methods.borrow_mut();
        if let Some(index) = visible.iter().position(|id| *id == control_id) {
            visible.remove(index);
            drop(visible);
            self.on_ime_hide();
        }
    }
}

/// A Servo-backed OHOS text editor. Its callbacks fire on the OHOS IME helper thread and forward
/// the typed text to the servo thread as [`Action`]s keyed by `id`.
struct ServoIme {
    id: u32,
    text_config: ohos_ime::TextConfig,
}

impl Ime for ServoIme {
    fn insert_text(&self, text: String) {
        send(Action::ImeInsertText { id: self.id, text });
    }

    fn delete_forward(&self, len: usize) {
        send(Action::ImeDeleteForward { id: self.id, len });
    }

    fn delete_backward(&self, len: usize) {
        send(Action::ImeDeleteBackward { id: self.id, len });
    }

    fn get_text_config(&self) -> &ohos_ime::TextConfig {
        &self.text_config
    }

    fn send_enter_key(&self, _enter_key: InputMethod_EnterKeyType) {
        send(Action::ImeSendEnter { id: self.id });
    }
}

struct OhosImeOptions {
    input_type: ohos_ime_sys::types::InputMethod_TextInputType,
    enterkey_type: InputMethod_EnterKeyType,
}

/// Translate Servo's [`InputMethodType`] (and whether the field is multiline) into the OHOS IME's
/// keyboard type and enter-key label. Mirrors servoshell's OHOS port.
fn convert_ime_options(input_method_type: InputMethodType, multiline: bool) -> OhosImeOptions {
    use ohos_ime_sys::types::InputMethod_TextInputType as IME_TextInputType;
    let input_fallback = IME_TextInputType::IME_TEXT_INPUT_TYPE_TEXT;
    let input_type = match input_method_type {
        InputMethodType::Color => input_fallback,
        InputMethodType::Date => input_fallback,
        InputMethodType::DatetimeLocal => IME_TextInputType::IME_TEXT_INPUT_TYPE_DATETIME,
        InputMethodType::Email => IME_TextInputType::IME_TEXT_INPUT_TYPE_EMAIL_ADDRESS,
        InputMethodType::Month => input_fallback,
        InputMethodType::Number => IME_TextInputType::IME_TEXT_INPUT_TYPE_NUMBER,
        InputMethodType::Password => IME_TextInputType::IME_TEXT_INPUT_TYPE_NEW_PASSWORD,
        InputMethodType::Search => IME_TextInputType::IME_TEXT_INPUT_TYPE_TEXT,
        InputMethodType::Tel => IME_TextInputType::IME_TEXT_INPUT_TYPE_PHONE,
        InputMethodType::Text => {
            if multiline {
                IME_TextInputType::IME_TEXT_INPUT_TYPE_MULTILINE
            } else {
                IME_TextInputType::IME_TEXT_INPUT_TYPE_TEXT
            }
        },
        InputMethodType::Time => input_fallback,
        InputMethodType::Url => IME_TextInputType::IME_TEXT_INPUT_TYPE_URL,
        InputMethodType::Week => input_fallback,
    };
    let enterkey_type = match (input_method_type, multiline) {
        (InputMethodType::Text, true) => InputMethod_EnterKeyType::IME_ENTER_KEY_NEWLINE,
        (InputMethodType::Text, false) => InputMethod_EnterKeyType::IME_ENTER_KEY_DONE,
        (InputMethodType::Search, false) => InputMethod_EnterKeyType::IME_ENTER_KEY_SEARCH,
        _ => InputMethod_EnterKeyType::IME_ENTER_KEY_UNSPECIFIED,
    };
    OhosImeOptions {
        input_type,
        enterkey_type,
    }
}

// ---- Bridge entry points (called from ACE threads via bridge.rs) ----

pub fn init_logging(min_level: i32) {
    let level = match min_level {
        0 => LevelFilter::Error,
        1 => LevelFilter::Warn,
        2 => LevelFilter::Info,
        3 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };
    let _ = hilog::Builder::new()
        .set_domain(hilog::LogDomain::new(0xE0C3))
        .set_tag("ServoArkWeb")
        .filter_level(level)
        .try_init();
}

pub fn initialize(options: InitOptions, lazy: bool) -> bool {
    guard("initialize", || {
        init_logging(2);
        panic::set_hook(Box::new(|info| error!("[arkweb] servo panic: {info}")));
        info!(
            "[arkweb] initialize: lazy={lazy} user_data_dir={:?} lang={:?} proxy={:?} extra_args={:?}",
            options.user_data_dir, options.lang, options.proxy, options.extra_args
        );

        // Servo needs a writable `config_dir` (used for the OHOS font cache and prefs). The OHOS
        // side passes the app's data dir as `--user-data-dir`; fall back to the sandbox-relative
        // app cache dir if it is absent.
        let config_dir = if options.user_data_dir.is_empty() {
            PathBuf::from("/data/storage/el2/base/cache/servo")
        } else {
            PathBuf::from(&options.user_data_dir).join("servo")
        };
        if let Err(error) = std::fs::create_dir_all(&config_dir) {
            error!("[arkweb] failed to create config dir {config_dir:?}: {error}");
        }

        if SERVO_CHANNEL.get().is_some() {
            info!("[arkweb] already initialized");
            return true;
        }
        let (tx, rx) = mpsc::channel::<Action>();
        let waker_chan = tx.clone();
        let proxy = options.proxy;
        match thread::Builder::new()
            .name("servo-main".into())
            .spawn(move || ServoThread::run(rx, waker_chan, config_dir, proxy, lazy))
        {
            Ok(_) => {
                // Publish the channel only once the draining thread is alive. On a spawn failure the
                // engine then stays uninitialized (and `initialize` remains retryable) instead of
                // installing a channel whose receiver never runs and silently swallowing every call.
                let _ = SERVO_CHANNEL.set(tx);
                true
            },
            Err(error) => {
                error!("[arkweb] failed to spawn servo-main thread: {error}");
                false
            },
        }
    })
}

pub fn shutdown() {
    guard("shutdown", || info!("[arkweb] shutdown"))
}

pub fn create_webview(
    window_handle: usize,
    width: u32,
    height: u32,
    client: SharedPtr<WebViewClient>,
) -> u32 {
    guard("create_webview", || {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let sync = Arc::new(SyncState::default());
        SYNC_STATES.lock().unwrap().insert(id, sync.clone());

        let Some(tx) = SERVO_CHANNEL.get() else {
            error!("[arkweb] create_webview before InitializeWebEngine");
            return id;
        };
        let (ack, ack_rx) = mpsc::channel();
        let _ = tx.send(Action::CreateWebView {
            id,
            window_handle,
            width,
            height,
            client: SendClient(client),
            sync,
            ack,
        });
        // Rendezvous: the servo thread only ever blocks in recv(), so this cannot deadlock.
        let _ = ack_rx.recv();
        id
    })
}

pub fn destroy_webview(id: u32) {
    guard("destroy_webview", || {
        let Some(tx) = SERVO_CHANNEL.get() else {
            return;
        };
        let (ack, ack_rx) = mpsc::channel();
        let _ = tx.send(Action::DestroyWebView { id, ack });
        let _ = ack_rx.recv();
        info!("[arkweb] destroy_webview id={id}");
    })
}

pub fn load_url(id: u32, url: &CxxString) {
    guard("load_url", || {
        send(Action::LoadUrl {
            id,
            url: url.to_string_lossy().into_owned(),
        })
    })
}

pub fn reload(id: u32) {
    guard("reload", || send(Action::Reload(id)))
}

pub fn go_back(id: u32) {
    guard("go_back", || send(Action::GoBack(id)))
}

pub fn navigate_back_or_forward(id: u32, step: i32) {
    guard("navigate_back_or_forward", || {
        send(Action::GoBackOrForward { id, step })
    })
}

pub fn go_forward(id: u32) {
    guard("go_forward", || send(Action::GoForward(id)))
}

pub fn resize(id: u32, width: u32, height: u32) {
    guard("resize", || send(Action::Resize { id, width, height }))
}

pub fn set_throttled(id: u32, throttled: bool) {
    guard("set_throttled", || {
        send(Action::SetThrottled { id, throttled })
    })
}

/// Bound on how long `OnPause` blocks the ACE UI thread waiting for Servo to
/// persist. The work is a few kilobytes with no `fsync`; the bound only exists so
/// a busy Servo thread cannot stall the host application.
const BACKGROUND_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

pub fn application_backgrounded() {
    guard("application_backgrounded", || {
        let (done, wait) = std::sync::mpsc::sync_channel(0);
        send(Action::ApplicationBackgrounded(done));
        if wait.recv_timeout(BACKGROUND_FLUSH_TIMEOUT).is_err() {
            error!("[arkweb] servo did not finish persisting before the background timeout");
        }
    })
}

pub fn focus(id: u32) {
    guard("focus", || send(Action::Focus(id)))
}

pub fn blur(id: u32) {
    // WebView has no explicit blur; focus is single-webview for the MVP.
    guard("blur", || info!("[arkweb] blur id={id}"))
}

pub fn touch_event(id: u32, kind: u8, x: f32, y: f32, pointer_id: i32) {
    guard("touch_event", || {
        send(Action::Touch {
            id,
            kind,
            x,
            y,
            pointer_id,
        })
    })
}

pub fn scroll_by(id: u32, dx: f32, dy: f32) {
    guard("scroll_by", || send(Action::Scroll { id, dx, dy }))
}

pub fn page_scroll(id: u32, up: bool, to_edge: bool) {
    guard("page_scroll", || {
        send(Action::PageScroll { id, up, to_edge })
    })
}

pub fn media_session_action(id: u32, action: i32) {
    guard("media_session_action", || {
        send(Action::MediaSessionAction { id, action })
    })
}

pub fn set_page_zoom(id: u32, zoom: f32) {
    guard("set_page_zoom", || send(Action::SetPageZoom { id, zoom }))
}

pub fn evaluate_javascript(id: u32, code: &CxxString) {
    guard("evaluate_javascript", || {
        send(Action::EvaluateJavaScript {
            id,
            code: code.to_string_lossy().into_owned(),
        })
    })
}

pub fn evaluate_javascript_with_callback(id: u32, eval_id: u64, code: &CxxString) {
    guard("evaluate_javascript_with_callback", || {
        let action = Action::EvaluateJavaScriptWithCallback {
            id,
            eval_id,
            code: code.to_string_lossy().into_owned(),
        };
        let queued = SERVO_CHANNEL
            .get()
            .is_some_and(|tx| tx.send(action).is_ok());
        // The C++ side already parked a callback under `eval_id`. If the engine is not running the
        // action is dropped and that callback (and the ArkTS `runJavaScript` promise) would hang
        // forever, so release it here. The live-engine paths deliver from the servo thread instead.
        if !queued {
            error!(
                "[arkweb] evaluate_javascript_with_callback before engine ready; releasing callback"
            );
            cxx::let_cxx_string!(value = "");
            crate::bridge::ffi_arkweb::deliver_js_result(eval_id, &value, false);
        }
    })
}

pub fn get_url(id: u32) -> String {
    guard("get_url", || {
        with_sync(id, |sync| sync.url.lock().unwrap().clone())
    })
}

pub fn get_title(id: u32) -> String {
    guard("get_title", || {
        with_sync(id, |sync| sync.title.lock().unwrap().clone())
    })
}

pub fn get_progress(id: u32) -> i32 {
    guard("get_progress", || {
        with_sync(id, |sync| sync.progress.load(Ordering::Relaxed))
    })
}

pub fn can_go_back(id: u32) -> bool {
    guard("can_go_back", || {
        with_sync(id, |sync| sync.can_back.load(Ordering::Relaxed))
    })
}

pub fn can_go_forward(id: u32) -> bool {
    guard("can_go_forward", || {
        with_sync(id, |sync| sync.can_fwd.load(Ordering::Relaxed))
    })
}

pub fn need_soft_keyboard(id: u32) -> bool {
    guard("need_soft_keyboard", || {
        with_sync(id, |sync| sync.ime_active.load(Ordering::Relaxed))
    })
}

pub fn get_media_playback_state(id: u32) -> i32 {
    guard("get_media_playback_state", || {
        with_sync(id, |sync| sync.playback_state.load(Ordering::Relaxed))
    })
}

pub fn resolve_js_dialog(dialog_id: u64, confirmed: bool, value: &CxxString) {
    guard("resolve_js_dialog", || {
        send(Action::ResolveJsDialog {
            dialog_id,
            confirmed,
            value: value.to_string(),
        })
    })
}

pub fn resolve_permission(request_id: u64, allow: bool) {
    guard("resolve_permission", || {
        send(Action::ResolvePermission { request_id, allow })
    })
}

pub fn resolve_http_auth(
    request_id: u64,
    confirmed: bool,
    username: &CxxString,
    password: &CxxString,
) {
    guard("resolve_http_auth", || {
        send(Action::ResolveHttpAuth {
            request_id,
            confirmed,
            username: username.to_string(),
            password: password.to_string(),
        })
    })
}

pub fn select_popup_continue(select_id: u64, indices: &CxxVector<i32>) {
    guard("select_popup_continue", || {
        send(Action::ResolveSelectPopup {
            select_id,
            indices: indices.iter().map(|&index| index.max(0) as usize).collect(),
            cancelled: false,
        })
    })
}

pub fn select_popup_cancel(select_id: u64) {
    guard("select_popup_cancel", || {
        send(Action::ResolveSelectPopup {
            select_id,
            indices: Vec::new(),
            cancelled: true,
        })
    })
}

pub fn file_picker_continue(picker_id: u64, paths: &CxxVector<CxxString>) {
    guard("file_picker_continue", || {
        send(Action::ResolveFilePicker {
            picker_id,
            paths: paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
            cancelled: false,
        })
    })
}

pub fn file_picker_cancel(picker_id: u64) {
    guard("file_picker_cancel", || {
        send(Action::ResolveFilePicker {
            picker_id,
            paths: Vec::new(),
            cancelled: true,
        })
    })
}

/// Translate an OHOS key event into a servo `KeyboardEvent`. `action`: 0 = down, 1 = up (ArkUI
/// `KeyAction`). `unicode` is the character value if any (0 otherwise). Returns whether the key was
/// mapped and dispatched, so ACE can fall back to its own handling for keys we do not consume.
pub fn key_event(id: u32, keycode: i32, action: i32, unicode: i32) -> bool {
    guard("key_event", || {
        let state = match action {
            0 => KeyState::Down,
            1 => KeyState::Up,
            _ => return false,
        };
        let Some(key) = oh_key_to_servo_key(keycode, unicode) else {
            return false;
        };
        // Report the dispatch as unhandled if the engine is not running, so ACE falls back to its
        // own key handling instead of assuming we consumed the event.
        let Some(tx) = SERVO_CHANNEL.get() else {
            error!("[arkweb] key_event before InitializeWebEngine");
            return false;
        };
        tx.send(Action::Key { id, key, state }).is_ok()
    })
}

pub fn cookie_get(url: &CxxString, include_http_only: bool) -> String {
    guard("cookie_get", || {
        let Some(tx) = SERVO_CHANNEL.get() else {
            return String::new();
        };
        let (ack, ack_rx) = mpsc::channel();
        let _ = tx.send(Action::GetCookie {
            url: url.to_string_lossy().into_owned(),
            include_http_only,
            ack,
        });
        ack_rx.recv().unwrap_or_default()
    })
}

pub fn cookie_set(url: &CxxString, value: &CxxString) -> bool {
    guard("cookie_set", || {
        let Some(tx) = SERVO_CHANNEL.get() else {
            return false;
        };
        let (ack, ack_rx) = mpsc::channel();
        let _ = tx.send(Action::SetCookie {
            url: url.to_string_lossy().into_owned(),
            value: value.to_string_lossy().into_owned(),
            ack,
        });
        ack_rx.recv().unwrap_or(false)
    })
}

pub fn cookie_clear() {
    guard("cookie_clear", || {
        let Some(tx) = SERVO_CHANNEL.get() else {
            return;
        };
        let (ack, ack_rx) = mpsc::channel();
        let _ = tx.send(Action::ClearCookies { ack });
        let _ = ack_rx.recv();
    })
}
