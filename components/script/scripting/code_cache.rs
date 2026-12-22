/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Script's side of the persistent JavaScript bytecode cache (`net::code_cache`).
//!
//! For an external classic or module script of a window, a lookup starts as soon as the response
//! arrives, and the body is hashed as it streams in. If the cache has a stencil for the script
//! and it matches the body, the encoding and the compile options, it is decoded and instantiated
//! instead of compiling the source. Otherwise the script is compiled to a stencil, and the
//! functions it compiles while the page loads are collected into it. Some time after the load
//! event, or when the document goes away, those stencils are encoded and stored.
//!
//! Anything that goes wrong on the cache side falls back to compiling from source, so the cache
//! can never fail a script.

use std::borrow::Cow;
use std::ffi::CStr;
use std::marker::PhantomData;
use std::ptr;
use std::time::{Duration, Instant};

use aws_lc_rs::digest::{Context, SHA256, digest};
use embedder_traits::ScriptToEmbedderChan;
use encoding_rs::{Encoding, UTF_8};
use js::context::JSContext;
use js::gc::Handle;
use js::glue::FreeTranscodeBuffer;
#[cfg(not(feature = "js-quickjs"))]
use js::glue::{DecodeStencil_C, EncodeStencil_C, EncodeStencilOffThread_C};
use js::jsapi::JS::{CollectDelazificationsResult, TranscodeResult};
use js::jsapi::{
    AbortCollectingDelazifications, AbortCollectingDelazifications1, Heap, InstantiateOptions,
    IsStencilCacheable, JSObject, JSScript, JSTracer, SetProcessBuildIdOp, already_AddRefed,
};
use js::offthread::FrontendContext;
use js::rust::wrappers2::{
    CompileGlobalScriptToStencil, CompileModuleScriptToStencil, InstantiateGlobalStencil,
    InstantiateModuleStencil, JS_ClearPendingException, StartCollectingDelazifications,
    StartCollectingDelazifications1,
};
use js::rust::{CompileOptionsWrapper, Stencil, transform_str_to_source_text};
use log::debug;
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use net_traits::Metadata;
use net_traits::code_cache::{
    CodeCacheClient, CodeCacheEntry, CodeCacheKey, CodeCacheLookup, CodeCacheLookupReply,
    CodeCacheRequest, CodeCacheValidation, SiteCodeCacheClient, local_site_key, site_key,
};
use net_traits::pub_domains::Site;
use script_bindings::js::JS_IsExceptionPending;
use script_bindings::trace::RootedTraceableBox;
use servo_base::generic_channel::{self, GenericReceiver, GenericSharedMemory, TryReceiveError};
use servo_base::id::WebViewId;
use servo_config::pref;
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::trace::JSTraceable;
use crate::dom::document::Document;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::engine::handle::current_js_engine_handle;
use crate::event_loop::script_thread::ScriptThread;
use crate::runtime::script_runtime::{IntroductionType, servo_build_id};
use crate::scripting::fetching_options::ScriptFetchOptions;
use crate::scripting::script_execution::{
    ClassicScript, ScriptOptions, fill_compile_options, maybe_associate_with_script,
};

/// Shorter scripts compile faster than their cache entry could be read, as in Firefox and
/// Chromium.
const MIN_SOURCE_LENGTH: usize = 1024;

/// How long the end of a script's body waits for the cache's answer at least, which is usually
/// there within a millisecond. Firefox gets the stencil with the response, and Chromium holds the
/// response until the answer arrives.
const LOOKUP_WAIT: Duration = Duration::from_millis(50);

/// How much longer the end of a script's body waits per megabyte of source. Reading an entry from
/// a cache thread is the late answer to expect, and it takes a few milliseconds per megabyte of
/// source, where compiling that megabyte instead takes tens.
const LOOKUP_WAIT_PER_MEGABYTE: Duration = Duration::from_millis(20);

/// How many scripts of one document may wait to be encoded.
const MAX_PENDING_SCRIPTS: usize = 256;

/// How long after a document compiled its first cacheable script its scripts are encoded at the
/// latest, for loads that never complete.
pub(crate) const CODE_CACHE_DEADLINE: Duration = Duration::from_secs(30);

/// The cache side of fetching one external classic or module script.
pub(crate) struct CodeCacheFetch {
    client: CodeCacheClient,
    key: CodeCacheKey,
    lookup: GenericReceiver<CodeCacheLookupReply>,
    body_hash: Context,
    body_length: u64,
}

impl CodeCacheFetch {
    /// Starts the lookup for the response of a script fetch made by `window`, if the script may
    /// be cached: a response of an eligible URL that may be stored, for a document with a site.
    pub(crate) fn start(window: &Window, metadata: &Metadata) -> Option<CodeCacheFetch> {
        let url = &metadata.final_url;
        if window.local_script_source().is_some() ||
            window.as_global_scope().unminified_js_dir().is_some()
        {
            return None;
        }
        let global = window.as_global_scope();
        if matches!(url.scheme(), "data" | "blob" | "about" | "javascript") {
            trace(global, "diskcache:disabled reason=policy", url);
            return None;
        }
        let SiteCodeCacheClient { site, client } = ScriptThread::code_cache_client()?;
        let local_site = || {
            window
                .is_top_level()
                .then(|| local_site_key(&window.get_url(), &pref!(js_code_cache_local_schemes)))
                .flatten()
        };
        // A navigation that was redirected to another site stays in its event loop. Its document
        // must not reach that site's entries from a content process.
        if servo_config::opts::get().multiprocess &&
            site_key(window.origin().immutable())
                .or_else(local_site)
                .as_deref() !=
                Some(&site)
        {
            trace(global, "diskcache:disabled reason=site", url);
            return None;
        }
        let top_level_site = match window.Document().determine_the_network_partition_key()? {
            Site::Tuple { scheme, host } => format!("{scheme}://{host}"),
            Site::Opaque(_) => local_site()?,
        };
        let key = CodeCacheKey {
            top_level_site,
            filename: url.as_str().to_owned(),
        };
        // An entry stored before the response forbade it contains the script's source too.
        if forbids_storage(metadata) {
            let _ = client.send(CodeCacheRequest::Forget { key });
            trace(global, "diskcache:disabled reason=policy", url);
            return None;
        }
        let (reply, lookup) = generic_channel::channel()?;
        client
            .send(CodeCacheRequest::Lookup {
                key: key.clone(),
                reply,
            })
            .ok()?;
        Some(CodeCacheFetch {
            client,
            key,
            lookup,
            body_hash: Context::new(&SHA256),
            body_length: 0,
        })
    }

    pub(crate) fn process_chunk(&mut self, chunk: &[u8]) {
        self.body_hash.update(chunk);
        self.body_length += chunk.len() as u64;
    }
}

/// Whether the response says it must not be stored, which also covers its compiled form: the
/// stencil contains the source.
fn forbids_storage(metadata: &Metadata) -> bool {
    let Some(headers) = &metadata.headers else {
        return false;
    };
    headers
        .get_all(http::header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|directive| directive.trim().eq_ignore_ascii_case("no-store"))
}

/// What the cache said when it asked for a script's stencil.
#[derive(Clone, Copy)]
struct Produce {
    generation: u64,
    max_size: u64,
}

/// Where, and for which script, a stencil is stored.
struct StoreTarget {
    client: CodeCacheClient,
    key: CodeCacheKey,
    validation: CodeCacheValidation,
    /// The cache's answer, or the lookup itself if it had not been answered when the script was
    /// compiled.
    produce: Result<Produce, GenericReceiver<CodeCacheLookupReply>>,
}

/// The record whose functions a pending encode collects.
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
enum CollectedRecord {
    Script(Box<Heap<*mut JSScript>>),
    Module(Box<Heap<*mut JSObject>>),
}

/// A record handed to [`register_for_encoding`].
#[derive(Clone, Copy)]
enum RecordHandle<'a> {
    Script(Handle<'a, *mut JSScript>),
    Module(Handle<'a, *mut JSObject>),
}

/// A script that was compiled to a stencil, waiting for its document to finish loading so that
/// the stencil includes the functions the page ran.
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct PendingEncode {
    record: CollectedRecord,
    stencil: Stencil,
    target: StoreTarget,
}

// SAFETY: the record is the only GC thing a pending encode holds.
#[expect(unsafe_code)]
unsafe impl JSTraceable for PendingEncode {
    unsafe fn trace(&self, tracer: *mut JSTracer) {
        match &self.record {
            CollectedRecord::Script(script) => unsafe { script.trace(tracer) },
            CollectedRecord::Module(module) => unsafe { module.trace(tracer) },
        }
    }
}

impl MallocSizeOf for PendingEncode {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        // The stencil belongs to SpiderMonkey, which reports it.
        0
    }
}

/// What a script is compiled as.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Classic,
    Module,
}

/// The outcome of [`obtain_record`].
enum Obtained {
    /// The cache takes no part: the caller compiles the source as it would without a cache.
    NotCached,
    Script(*mut JSScript),
    Module(*mut JSObject),
    /// The source failed to compile, and the exception is pending.
    Failed,
}

/// <https://html.spec.whatwg.org/multipage/#creating-a-classic-script>, for an external classic
/// script fetched with a [`CodeCacheFetch`]: decodes the cached stencil if it matches, and
/// otherwise compiles the source and registers the script with `document` for encoding.
#[expect(clippy::too_many_arguments)]
pub(crate) fn create_a_classic_script(
    cx: &mut JSContext,
    global: &GlobalScope,
    document: &Document,
    fetch: CodeCacheFetch,
    encoding: &'static Encoding,
    source: Cow<'_, str>,
    url: ServoUrl,
    options: ScriptOptions,
    fetch_options: ScriptFetchOptions,
    introduction_type: Option<&'static CStr>,
) -> RootedTraceableBox<ClassicScript> {
    let line_number = 1;
    let compile_options =
        fill_compile_options(cx, url.as_str(), options, introduction_type, line_number);
    let fingerprint =
        options_fingerprint(cx, Kind::Classic, options, introduction_type, line_number);
    let obtained = obtain_record(
        cx,
        global,
        document,
        fetch,
        encoding,
        &source,
        &url,
        &compile_options,
        fingerprint,
        Kind::Classic,
    );
    match obtained {
        Obtained::Script(record) => {
            rooted!(&in(cx) let record = record);
            maybe_associate_with_script(cx, record.handle(), url, fetch_options);
            ClassicScript::with_record(record.get(), options)
        },
        Obtained::Failed => ClassicScript::with_pending_exception(cx, options),
        Obtained::NotCached | Obtained::Module(_) => global.create_a_classic_script(
            cx,
            source,
            url,
            options,
            fetch_options,
            introduction_type,
            line_number,
        ),
    }
}

/// The ParseModule step of <https://html.spec.whatwg.org/multipage/#creating-a-javascript-module-script>
/// for an external module script fetched with a [`CodeCacheFetch`]: the module record from the
/// cache, or compiled and registered with `document` for encoding. Null, with the exception
/// pending, if the source fails to compile, and `None` if the cache takes no part.
#[expect(clippy::too_many_arguments)]
pub(crate) fn compile_module(
    cx: &mut JSContext,
    global: &GlobalScope,
    document: &Document,
    fetch: CodeCacheFetch,
    source: &str,
    url: &ServoUrl,
    compile_options: &CompileOptionsWrapper,
    introduction_type: Option<&'static CStr>,
    line_number: u32,
) -> Option<*mut JSObject> {
    let fingerprint = options_fingerprint(
        cx,
        Kind::Module,
        ScriptOptions::empty(),
        introduction_type,
        line_number,
    );
    match obtain_record(
        cx,
        global,
        document,
        fetch,
        UTF_8,
        source,
        url,
        compile_options,
        fingerprint,
        Kind::Module,
    ) {
        Obtained::Module(module) => Some(module),
        Obtained::Failed => Some(ptr::null_mut()),
        Obtained::NotCached | Obtained::Script(_) => None,
    }
}

/// Decodes the cached stencil of a script if it matches `source`, or else compiles `source` to a
/// stencil and registers the record for encoding.
#[expect(clippy::too_many_arguments)]
#[expect(unsafe_code)]
fn obtain_record(
    cx: &mut JSContext,
    global: &GlobalScope,
    document: &Document,
    fetch: CodeCacheFetch,
    encoding: &'static Encoding,
    source: &str,
    url: &ServoUrl,
    compile_options: &CompileOptionsWrapper,
    options_fingerprint: u64,
    kind: Kind,
) -> Obtained {
    let CodeCacheFetch {
        client,
        key,
        lookup,
        body_hash,
        body_length,
    } = fetch;
    if source.len() < MIN_SOURCE_LENGTH {
        return Obtained::NotCached;
    }
    let validation = CodeCacheValidation {
        body_hash: body_hash.finish().as_ref().try_into().unwrap(),
        body_length,
        encoding: encoding.name().to_owned(),
        options_fingerprint,
    };

    // The lookup started when the response arrived, but a body served by the HTTP cache ends
    // before the answer does.
    let waited = Instant::now();
    let megabytes = (source.len() / 1_000_000) as u32;
    let reply = lookup.try_recv_timeout(LOOKUP_WAIT + LOOKUP_WAIT_PER_MEGABYTE * megabytes);
    debug!("waited {:?} for the code cache: {url}", waited.elapsed());
    let mut late = false;
    let produce = match reply {
        Ok(CodeCacheLookupReply {
            generation,
            max_size,
            lookup: CodeCacheLookup::Hit(entry),
        }) => {
            let entry_id = entry.entry_id;
            let reason = match decode_entry(cx, compile_options, &entry, &validation, source) {
                Ok(decoded) => {
                    let stencil = *decoded.stencil;
                    let options = instantiate_options(compile_options);
                    let obtained = match kind {
                        Kind::Classic => {
                            rooted!(&in(cx) let script = unsafe {
                                InstantiateGlobalStencil(cx, &options, stencil, ptr::null_mut())
                            });
                            (!script.is_null()).then(|| Obtained::Script(script.get()))
                        },
                        Kind::Module => {
                            rooted!(&in(cx) let module = unsafe {
                                InstantiateModuleStencil(cx, &options, stencil, ptr::null_mut())
                            });
                            (!module.is_null()).then(|| Obtained::Module(module.get()))
                        },
                    };
                    if let Some(obtained) = obtained {
                        let _ = client.send(CodeCacheRequest::Used { key, entry_id });
                        trace(global, "load:diskcache", url);
                        return obtained;
                    }
                    clear_cache_exception(cx);
                    "instantiate"
                },
                Err(reason) => reason,
            };
            let _ = client.send(CodeCacheRequest::Evict {
                key: key.clone(),
                entry_id,
            });
            trace(global, &format!("load:fallback reason={reason}"), url);
            Ok(Produce {
                generation,
                max_size,
            })
        },
        Ok(CodeCacheLookupReply {
            generation,
            max_size,
            lookup: CodeCacheLookup::Miss { produce },
        }) => {
            if !produce {
                trace(global, "load:source", url);
                return Obtained::NotCached;
            }
            Ok(Produce {
                generation,
                max_size,
            })
        },
        Err(TryReceiveError::Empty) => {
            late = true;
            Err(lookup)
        },
        Err(TryReceiveError::ReceiveError(_)) => {
            trace(global, "load:source", url);
            return Obtained::NotCached;
        },
    };
    // SpiderMonkey's stencil contains the source. QuickJS's entries leave it out, and can be
    // smaller than the source.
    if cfg!(not(feature = "js-quickjs")) &&
        produce
            .as_ref()
            .is_ok_and(|produce| source.len() as u64 > produce.max_size)
    {
        trace(global, "diskcache:disabled reason=toolarge", url);
        return Obtained::NotCached;
    }
    trace(
        global,
        if late {
            "load:source reason=late"
        } else {
            "load:source"
        },
        url,
    );

    let mut source_text = transform_str_to_source_text(source);
    let stencil = unsafe {
        Stencil::from_raw(match kind {
            Kind::Classic => {
                CompileGlobalScriptToStencil(cx, compile_options.ptr, &mut source_text)
            },
            Kind::Module => CompileModuleScriptToStencil(cx, compile_options.ptr, &mut source_text),
        })
    };
    if stencil.is_null() {
        return Obtained::Failed;
    }
    let target = StoreTarget {
        client,
        key,
        validation,
        produce,
    };
    let options = instantiate_options(compile_options);
    let (obtained, registered) = match kind {
        Kind::Classic => {
            rooted!(&in(cx) let script = unsafe {
                InstantiateGlobalStencil(cx, &options, *stencil, ptr::null_mut())
            });
            if script.is_null() {
                return Obtained::Failed;
            }
            let registered = register_for_encoding(
                cx,
                document,
                RecordHandle::Script(script.handle()),
                stencil,
                target,
            );
            (Obtained::Script(script.get()), registered)
        },
        Kind::Module => {
            rooted!(&in(cx) let module = unsafe {
                InstantiateModuleStencil(cx, &options, *stencil, ptr::null_mut())
            });
            if module.is_null() {
                return Obtained::Failed;
            }
            let registered = register_for_encoding(
                cx,
                document,
                RecordHandle::Module(module.handle()),
                stencil,
                target,
            );
            (Obtained::Module(module.get()), registered)
        },
    };
    if registered {
        trace(global, "diskcache:register", url);
    } else {
        trace(global, "diskcache:disabled reason=uncacheable", url);
    }
    obtained
}

/// A stencil decoded from a cache entry, which may read the entry's bytes until it is released.
struct DecodedStencil<'entry> {
    stencil: Stencil,
    entry: PhantomData<&'entry CodeCacheEntry>,
}

/// Decodes `entry` if it was stored for exactly this script, whose text is `source`.
#[expect(unsafe_code)]
fn decode_entry<'entry>(
    cx: &mut JSContext,
    compile_options: &CompileOptionsWrapper,
    entry: &'entry CodeCacheEntry,
    validation: &CodeCacheValidation,
    #[cfg_attr(not(feature = "js-quickjs"), expect(unused_variables))] source: &str,
) -> Result<DecodedStencil<'entry>, &'static str> {
    if entry.validation != *validation {
        return Err("mismatch");
    }
    let mut raw_stencil = ptr::null_mut();
    #[cfg(not(feature = "js-quickjs"))]
    let result = {
        // The decoder requires 4-byte alignment. Shared memory is page aligned, and allocations
        // of this size are aligned in practice; anything else is copied.
        let copy = (entry.stencil.as_ptr().align_offset(4) != 0).then(|| {
            let mut words = vec![0u32; entry.stencil.len().div_ceil(4)];
            // SAFETY: `words` has room for the stencil's bytes, and the two do not overlap.
            unsafe {
                ptr::copy_nonoverlapping(
                    entry.stencil.as_ptr(),
                    words.as_mut_ptr() as *mut u8,
                    entry.stencil.len(),
                )
            };
            words
        });
        let data = copy
            .as_ref()
            .map_or(entry.stencil.as_ptr(), |words| words.as_ptr() as *const u8);
        unsafe {
            DecodeStencil_C(
                cx.raw_cx(),
                compile_options.ptr,
                data,
                entry.stencil.len(),
                &mut raw_stencil,
            )
        }
    };
    // QuickJS reads unaligned bytecode, from the entry itself: the returned stencil borrows it.
    #[cfg(feature = "js-quickjs")]
    let result = unsafe {
        js::quickjs::decode_stencil_borrowing(
            cx.raw_cx(),
            compile_options.ptr,
            entry.stencil.as_ptr(),
            entry.stencil.len(),
            Some(source),
            &mut raw_stencil,
        )
    };
    if result != TranscodeResult::Ok {
        clear_cache_exception(cx);
        return Err(if result == TranscodeResult::Failure_BadBuildId {
            "build"
        } else {
            "decode"
        });
    }
    Ok(DecodedStencil {
        stencil: unsafe {
            Stencil::from_raw(already_AddRefed {
                _phantom_0: Default::default(),
                mRawPtr: raw_stencil,
            })
        },
        entry: PhantomData,
    })
}

/// Clears an exception that a failed decode or instantiation left. Scripts are only created
/// with no exception pending, so it can only come from the cache attempt.
#[expect(unsafe_code)]
fn clear_cache_exception(cx: &mut JSContext) {
    if JS_IsExceptionPending(cx) {
        unsafe { JS_ClearPendingException(cx) };
    }
}

/// Starts collecting the functions `record` compiles into `stencil` and registers it with
/// `document` for encoding. Returns false if the script can't be cached.
#[expect(unsafe_code)]
fn register_for_encoding(
    cx: &mut JSContext,
    document: &Document,
    record: RecordHandle<'_>,
    stencil: Stencil,
    target: StoreTarget,
) -> bool {
    if !unsafe { IsStencilCacheable(*stencil) } ||
        document.code_cache_pending_count() >= MAX_PENDING_SCRIPTS
    {
        return false;
    }
    let mut collecting = CollectDelazificationsResult::NotSupported;
    let started = match record {
        RecordHandle::Script(script) => unsafe {
            StartCollectingDelazifications(cx, script, *stencil, &mut collecting)
        },
        RecordHandle::Module(module) => unsafe {
            StartCollectingDelazifications1(cx, module, *stencil, &mut collecting)
        },
    };
    if !started || collecting != CollectDelazificationsResult::NewlyStarted {
        return false;
    }
    document.add_code_cache_pending(|pending| {
        pending.push(PendingEncode {
            record: match record {
                RecordHandle::Script(script) => CollectedRecord::Script(Heap::boxed(script.get())),
                RecordHandle::Module(module) => CollectedRecord::Module(Heap::boxed(module.get())),
            },
            stencil,
            target,
        })
    });
    true
}

/// A stencil to encode and store, away from the script thread.
struct EncodeJob {
    stencil: Stencil,
    client: CodeCacheClient,
    key: CodeCacheKey,
    validation: CodeCacheValidation,
    produce: Produce,
}

/// Ends the collection of each script's functions and hands the stencils to a thread that encodes
/// them and gives them to the cache: encoding copies stencils of tens of megabytes, which must not
/// hold up the page.
#[expect(unsafe_code)]
pub(crate) fn encode(global: &GlobalScope, pending: &mut [PendingEncode]) {
    let tracer = Tracer::new(global);
    let mut jobs = Vec::new();
    for pending in pending {
        match &pending.record {
            CollectedRecord::Script(script) => unsafe {
                AbortCollectingDelazifications(script.get())
            },
            CollectedRecord::Module(module) => unsafe {
                AbortCollectingDelazifications1(module.get())
            },
        }
        let target = &pending.target;
        let produce = match &target.produce {
            Ok(produce) => *produce,
            Err(lookup) => match lookup.try_recv() {
                Ok(CodeCacheLookupReply {
                    generation,
                    max_size,
                    lookup: CodeCacheLookup::Miss { produce: true },
                }) => Produce {
                    generation,
                    max_size,
                },
                _ => {
                    tracer.trace("diskcache:giveup", &target.key.filename);
                    continue;
                },
            },
        };
        jobs.push(EncodeJob {
            stencil: std::mem::replace(&mut pending.stencil, null_stencil()),
            client: target.client.clone(),
            key: target.key.clone(),
            validation: target.validation.clone(),
            produce,
        });
    }
    if jobs.is_empty() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("CodeCacheEncode".to_owned())
        .spawn(move || {
            let frontend_context = FrontendContext::new();
            for job in jobs {
                encode_job(&frontend_context, job, &tracer);
            }
        });
    if let Err(error) = spawned {
        debug!("could not start encoding for the code cache: {error}");
    }
}

#[expect(unsafe_code)]
fn encode_job(
    #[cfg_attr(feature = "js-quickjs", expect(unused_variables))]
    frontend_context: &FrontendContext,
    job: EncodeJob,
    tracer: &Tracer,
) {
    let mut data = ptr::null_mut();
    let mut length = 0;
    #[cfg(not(feature = "js-quickjs"))]
    let result = unsafe {
        EncodeStencilOffThread_C(**frontend_context, *job.stencil, &mut data, &mut length)
    };
    // QuickJS leaves out the script's text, which the decoder gets from the body: an entry is
    // only used for a body with the same hash.
    #[cfg(feature = "js-quickjs")]
    let result = unsafe {
        js::quickjs::encode_stencil_without_source(
            ptr::null_mut(),
            *job.stencil,
            &mut data,
            &mut length,
        )
    };
    if result != TranscodeResult::Ok {
        tracer.trace("diskcache:failed", &job.key.filename);
        return;
    }
    if length as u64 > job.produce.max_size {
        unsafe { FreeTranscodeBuffer(data, length) };
        tracer.trace("diskcache:toolarge", &job.key.filename);
        return;
    }
    // SAFETY: on success, `data` points to `length` bytes that we own until freed.
    let stencil =
        GenericSharedMemory::from_bytes(unsafe { std::slice::from_raw_parts(data, length) });
    unsafe { FreeTranscodeBuffer(data, length) };
    let filename = job.key.filename.clone();
    let _ = job.client.send(CodeCacheRequest::Store {
        key: job.key,
        validation: job.validation,
        stencil,
        generation: job.produce.generation,
    });
    tracer.trace("diskcache:encoded", &filename);
}

/// A stencil that holds nothing, left behind by a stencil that was moved out.
#[expect(unsafe_code)]
fn null_stencil() -> Stencil {
    unsafe {
        Stencil::from_raw(already_AddRefed {
            _phantom_0: Default::default(),
            mRawPtr: ptr::null_mut(),
        })
    }
}

/// A classic script to compile into the code cache before any document loads it.
pub struct PrimeScript {
    pub url: ServoUrl,
    /// The script's body as fetching `url` returns it, or `None` to read a `file` URL from disk.
    pub body: Option<Vec<u8>>,
}

/// What [`prime_code_cache`] did with a script.
#[derive(Debug)]
pub enum PrimeOutcome {
    Stored {
        length: usize,
    },
    AlreadyCached,
    /// The cache stores a script only once it was used twice.
    NotWanted,
    TooLarge {
        length: usize,
    },
    /// The script's URL has no site the cache can file it under.
    NoSite,
    TooShort,
    Unreadable(String),
    Failed(&'static str),
}

/// Compiles `scripts` as a `<script src>` without `crossorigin` in a UTF-8 top-level document of
/// the script's own site compiles them, and hands their stencils to the code cache through the
/// client `client_for` gives for that site, unless the cache already has them. A document that
/// later loads the same bytes from the same URL then starts warm. If anything about that load
/// differs, the entry does not match, and the document compiles and stores the script as it would
/// without it.
///
/// Runs on the calling thread, with a JavaScript runtime of its own.
#[expect(unsafe_code)]
pub fn prime_code_cache(
    scripts: Vec<PrimeScript>,
    client_for: impl Fn(&str) -> Option<CodeCacheClient>,
) -> Vec<(ServoUrl, PrimeOutcome)> {
    let mut runtime = js::rust::Runtime::new(current_js_engine_handle());
    #[cfg(feature = "js-quickjs")]
    crate::runtime::script_runtime::apply_native_kernels_pref(&runtime);
    // Encoding asks for the build id, whose op script threads set when they start.
    unsafe { SetProcessBuildIdOp(Some(servo_build_id)) };
    let cx = runtime.cx();
    scripts
        .into_iter()
        .map(|script| (script.url.clone(), prime_script(cx, script, &client_for)))
        .collect()
}

#[expect(unsafe_code)]
fn prime_script(
    cx: &mut JSContext,
    script: PrimeScript,
    client_for: &impl Fn(&str) -> Option<CodeCacheClient>,
) -> PrimeOutcome {
    let PrimeScript { url, body } = script;
    let local_site = local_site_key(&url, &pref!(js_code_cache_local_schemes));
    let Some(site) = site_key(&url.origin()).or(local_site.clone()) else {
        return PrimeOutcome::NoSite;
    };
    let Some(client) = client_for(&site) else {
        return PrimeOutcome::NoSite;
    };
    let body = match body {
        Some(body) => body,
        None => match url
            .to_file_path()
            .map_err(|_| "not a file URL".to_owned())
            .and_then(|path| std::fs::read(path).map_err(|error| error.to_string()))
        {
            Ok(body) => body,
            Err(error) => return PrimeOutcome::Unreadable(error),
        },
    };
    let (source, _, _) = UTF_8.decode(&body);
    if source.len() < MIN_SOURCE_LENGTH {
        return PrimeOutcome::TooShort;
    }

    // A local document's origin is opaque, so the responses of its scripts are CORS-cross-origin.
    let mut options = ScriptOptions::External;
    options.set(ScriptOptions::MutedErrors, local_site.is_some());
    let introduction_type = Some(IntroductionType::SRC_SCRIPT);
    let validation = CodeCacheValidation {
        body_hash: digest(&SHA256, &body).as_ref().try_into().unwrap(),
        body_length: body.len() as u64,
        encoding: UTF_8.name().to_owned(),
        options_fingerprint: options_fingerprint(cx, Kind::Classic, options, introduction_type, 1),
    };
    let key = CodeCacheKey {
        top_level_site: site,
        filename: url.as_str().to_owned(),
    };
    let Some((reply, lookup)) = generic_channel::channel() else {
        return PrimeOutcome::Failed("channel");
    };
    if client
        .send(CodeCacheRequest::Lookup {
            key: key.clone(),
            reply,
        })
        .is_err()
    {
        return PrimeOutcome::Failed("cache");
    }
    let Ok(reply) = lookup.recv() else {
        return PrimeOutcome::Failed("cache");
    };
    match reply.lookup {
        CodeCacheLookup::Hit(entry) if entry.validation == validation => {
            return PrimeOutcome::AlreadyCached;
        },
        CodeCacheLookup::Miss { produce: false } => return PrimeOutcome::NotWanted,
        _ => {},
    }

    let compile_options = fill_compile_options(cx, url.as_str(), options, introduction_type, 1);
    let mut source_text = transform_str_to_source_text(&source);
    let stencil = unsafe {
        Stencil::from_raw(CompileGlobalScriptToStencil(
            cx,
            compile_options.ptr,
            &mut source_text,
        ))
    };
    if stencil.is_null() {
        clear_cache_exception(cx);
        return PrimeOutcome::Failed("compile");
    }
    if !unsafe { IsStencilCacheable(*stencil) } {
        return PrimeOutcome::Failed("uncacheable");
    }
    let mut data = ptr::null_mut();
    let mut length = 0;
    #[cfg(not(feature = "js-quickjs"))]
    let result = unsafe { EncodeStencil_C(cx.raw_cx(), *stencil, &mut data, &mut length) };
    #[cfg(feature = "js-quickjs")]
    let result = unsafe {
        js::quickjs::encode_stencil_without_source(cx.raw_cx(), *stencil, &mut data, &mut length)
    };
    if result != TranscodeResult::Ok {
        clear_cache_exception(cx);
        return PrimeOutcome::Failed("encode");
    }
    // SAFETY: on success, `data` points to `length` bytes that we own until freed.
    let encoded =
        GenericSharedMemory::from_bytes(unsafe { std::slice::from_raw_parts(data, length) });
    unsafe { FreeTranscodeBuffer(data, length) };
    if length as u64 > reply.max_size {
        return PrimeOutcome::TooLarge { length };
    }
    let _ = client.send(CodeCacheRequest::Store {
        key,
        validation,
        stencil: encoded,
        generation: reply.generation,
    });
    PrimeOutcome::Stored { length }
}

fn instantiate_options(options: &CompileOptionsWrapper) -> InstantiateOptions {
    // As SpiderMonkey's `InstantiateOptions(const ReadOnlyCompileOptions&)`.
    #[expect(unsafe_code)]
    let base = unsafe { &(*options.ptr)._base };
    InstantiateOptions {
        skipFilenameValidation: base.skipFilenameValidation_,
        hideScriptFromDebugger: base.hideScriptFromDebugger_,
        deferDebugMetadata: base.deferDebugMetadata_,
        eagerDelazificationStrategy_: base.eagerDelazificationStrategy_,
        eagerBaselineStrategy_: base.eagerBaselineStrategy_,
    }
}

/// A hash of what goes into compiling a script besides its source and filename: everything
/// `fill_compile_options` derives the options from, and the prefs that change parsing. A
/// change to how Servo builds the options changes the build id, which empties the cache.
#[cfg_attr(feature = "js-quickjs", expect(unsafe_code))]
fn options_fingerprint(
    cx: &JSContext,
    kind: Kind,
    options: ScriptOptions,
    introduction_type: Option<&'static CStr>,
    line_number: u32,
) -> u64 {
    let mut input = vec![kind as u8, options.bits()];
    input.extend_from_slice(&line_number.to_le_bytes());
    input.extend_from_slice(introduction_type.map_or(&b""[..], CStr::to_bytes));
    input.push(pref!(js_asmjs_enabled) as u8);
    // QuickJS compiles inlined calls and its native kernels into the bytecode: an entry compiled
    // with other switches would run otherwise than the runtime asks.
    #[cfg(feature = "js-quickjs")]
    {
        // SAFETY: `cx` is the live context of this thread.
        let raw_cx = unsafe { cx.raw_cx_no_gc() };
        input.push(unsafe { js::quickjs::call_inlining(raw_cx) } as u8);
        input.push(unsafe { js::quickjs::native_kernels(raw_cx) } as u8);
    }
    #[cfg(not(feature = "js-quickjs"))]
    let _ = cx;
    let hash = digest(&SHA256, &input);
    u64::from_le_bytes(hash.as_ref()[..8].try_into().unwrap())
}

fn trace(global: &GlobalScope, event: &str, url: &ServoUrl) {
    trace_filename(global, event, url.as_str());
}

/// Reports a cache decision, as a console message if `js_code_cache_trace` is set, for tests. The
/// message is at info level: release builds of servoshell compile out debug logging.
fn trace_filename(global: &GlobalScope, event: &str, filename: &str) {
    Tracer::new(global).trace(event, filename);
}

/// Reports cache decisions as [`trace_filename`] does, from any thread.
struct Tracer(Option<(ScriptToEmbedderChan, Option<WebViewId>)>);

impl Tracer {
    fn new(global: &GlobalScope) -> Tracer {
        Tracer(pref!(js_code_cache_trace).then(|| {
            (
                global.script_to_embedder_chan().clone(),
                global.webview_id(),
            )
        }))
    }

    fn trace(&self, event: &str, filename: &str) {
        debug!("code cache: {event} {filename}");
        if let Some((chan, webview_id)) = &self.0 {
            let _ = chan.send(embedder_traits::EmbedderMsg::ShowConsoleApiMessage(
                *webview_id,
                embedder_traits::ConsoleLogLevel::Info,
                format!("code-cache event:{event} url:{filename}"),
            ));
        }
    }
}
