/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Tests of the JavaScript bytecode cache across restarts.
//!
//! Each test starts an HTTP server and runs its phases in child processes of this binary that
//! share one profile directory, like a browser that is restarted. A child loads a page with one
//! external script, waits until the cache has made its decision about the script, and prints the
//! cache events, the page's result and the cache entries for the test to check.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs};

use common::{ServoTest, WebViewDelegateImpl, evaluate_javascript};
use http::{HeaderName, HeaderValue};
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use net::test_util::{Server, make_body, make_server, replace_host_table};
use servo::{CodeCachePrimeScript, JSValue, Preferences, WebViewBuilder, run_content_process};
use servo_config::opts::Opts;
use servo_url::ServoUrl;

/// The argument that makes this binary run one phase of a test instead of the tests.
const PHASE: &str = "--code-cache-phase";

/// The prefix of the lines a phase prints for its test.
const OUTPUT: &str = "code-cache-test";

/// The events after which the cache makes no more decisions about a script.
const FINAL_EVENTS: &[&str] = &[
    "load:diskcache",
    "diskcache:encoded",
    "diskcache:giveup",
    "diskcache:failed",
    "diskcache:toolarge",
    "diskcache:disabled reason=toolarge",
    "diskcache:disabled reason=policy",
    "diskcache:disabled reason=site",
    "diskcache:disabled reason=uncacheable",
];

/// The function of [`script`] that computes its result.
const ANSWER: &str = "function answer() { return helper20(helper1(21)) - 1; }";

/// A script larger than the cache's minimum, whose result depends on `version`. Versions of
/// the same length give scripts of the same length.
fn script(version: &str) -> String {
    let mut script = String::new();
    for index in 0..64 {
        script += &format!("function helper{index}(value) {{ return value + {index}; }}\n");
    }
    script += &format!("{ANSWER}\n");
    script += &format!("window.result = '{version}:' + answer();\n");
    script
}

struct ServerState {
    script: String,
    cache_control: Option<&'static str>,
    script_requests: usize,
}

struct TestServer {
    server: Server,
    url: ServoUrl,
    state: Arc<Mutex<ServerState>>,
}

impl TestServer {
    /// Serves `/lib.js`, a page at `/` that loads it, a page at `/cross-site` that loads it from
    /// `localhost` whatever the page's host, and a redirect to the page on `b.test` at `/to-b`.
    fn start() -> Self {
        let state = Arc::new(Mutex::new(ServerState {
            script: script("v1"),
            cache_control: None,
            script_requests: 0,
        }));
        let handler_state = state.clone();
        let handler =
            move |request: HyperRequest<Incoming>,
                  response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
                let mut state = handler_state.lock().unwrap();
                let port = request
                    .headers()
                    .get(http::header::HOST)
                    .and_then(|host| host.to_str().ok())
                    .and_then(|host| host.rsplit_once(':'))
                    .map(|(_, port)| port.to_owned())
                    .unwrap_or_default();
                let (content_type, body) = match request.uri().path() {
                    "/to-b" => {
                        *response.status_mut() = http::StatusCode::FOUND;
                        response.headers_mut().insert(
                            http::header::LOCATION,
                            HeaderValue::from_str(&format!("http://b.test:{port}/")).unwrap(),
                        );
                        ("text/html", String::new())
                    },
                    "/lib.js" | "/module/lib.js" => {
                        state.script_requests += 1;
                        if let Some(cache_control) = state.cache_control {
                            response.headers_mut().insert(
                                http::header::CACHE_CONTROL,
                                HeaderValue::from_static(cache_control),
                            );
                        }
                        ("text/javascript", state.script.clone())
                    },
                    "/cross-site" => (
                        "text/html",
                        format!(
                            "<!doctype html><script src='http://localhost:{port}/lib.js'></script>"
                        ),
                    ),
                    "/module" => (
                        "text/html",
                        "<!doctype html><script type=module src='/module/lib.js'></script>"
                            .to_owned(),
                    ),
                    "/module-as-classic" => (
                        "text/html",
                        "<!doctype html><script src='/module/lib.js'></script>".to_owned(),
                    ),
                    // A message to itself on every message: its event loop always has a task.
                    "/busy" => (
                        "text/html",
                        "<!doctype html><script src='lib.js'></script><script>
                            addEventListener('message', () => postMessage('', '*'));
                            postMessage('', '*');
                        </script>"
                            .to_owned(),
                    ),
                    _ => (
                        "text/html",
                        "<!doctype html><script src='lib.js'></script>".to_owned(),
                    ),
                };
                response.headers_mut().insert(
                    HeaderName::from_static("content-type"),
                    HeaderValue::from_static(content_type),
                );
                *response.body_mut() = make_body(body.into_bytes());
            };
        let (server, url) = make_server(handler);
        Self {
            server,
            url: url.url(),
            state,
        }
    }

    fn set_script(&self, version: &str) {
        self.state.lock().unwrap().script = script(version);
    }

    fn set_cache_control(&self, cache_control: &'static str) {
        self.state.lock().unwrap().cache_control = Some(cache_control);
    }

    fn take_script_requests(&self) -> usize {
        std::mem::take(&mut self.state.lock().unwrap().script_requests)
    }

    fn url_on_host(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.url.port().unwrap())
    }
}

#[derive(Debug)]
struct Entry {
    site: String,
    top_level_site: String,
    size: u64,
    uses: u64,
}

/// What a phase reports about the script.
#[derive(Debug)]
struct PhaseOutput {
    events: Vec<String>,
    result: String,
    /// The text of the script's function `answer`, as `toString` gives it.
    source: String,
    entries: Vec<Entry>,
    /// What priming the cache did, with `--prime`.
    primed: Vec<String>,
}

/// Runs a phase in a child process: loads `url` with the profile in `dir`. `flags` are
/// `--http-cache` (also keep the HTTP cache in `dir`), `--clear` (clear the caches before the
/// load), `--multiprocess`, `--hosts` (resolve `a.test` and `b.test` to the loopback address),
/// `--reader-thread` (read entries on a thread of the cache), `--lookup-delay=<ms>` (delay that
/// thread's answers to lookups), `--cache-size=<bytes>`, `--prime=<version>` (prime the cache
/// with `lib.js` next to `url` before the load, with the body of that version of the script, or
/// read from disk for `file`), `--idle-wait=<ms>` (how long encoding waits for the script thread
/// to be idle at most) and `--wait=<ms>` (how long the phase waits for the cache's decision,
/// 20 s by default).
fn run_phase(dir: &Path, url: &str, flags: &[&str]) -> PhaseOutput {
    let output = Command::new(env::current_exe().unwrap())
        .arg(PHASE)
        .arg(dir)
        .arg(url)
        .args(flags)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "phase failed with {}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let mut phase = PhaseOutput {
        events: Vec::new(),
        result: String::new(),
        source: String::new(),
        entries: Vec::new(),
        primed: Vec::new(),
    };
    for line in stdout.lines() {
        let Some(line) = line.strip_prefix(OUTPUT) else {
            continue;
        };
        let fields: Vec<_> = line.split('\t').skip(1).collect();
        match fields[..] {
            ["event", event] => phase.events.push(event.to_owned()),
            ["result", result] => phase.result = result.to_owned(),
            ["source", source] => phase.source = source.to_owned(),
            ["entry", site, top_level_site, size, uses] => phase.entries.push(Entry {
                site: site.to_owned(),
                top_level_site: top_level_site.to_owned(),
                size: size.parse().unwrap(),
                uses: uses.parse().unwrap(),
            }),
            ["prime", outcome] => phase.primed.push(outcome.to_owned()),
            _ => panic!("unexpected phase output {line:?}"),
        }
    }
    phase
}

const STORED: &[&str] = &["load:source", "diskcache:register", "diskcache:encoded"];
const USED: &[&str] = &["load:diskcache"];

fn assert_stored(phase: &PhaseOutput, result: &str) {
    assert_eq!(phase.events, STORED, "{phase:?}");
    assert_eq!(phase.result, result, "{phase:?}");
    assert_eq!(phase.entries.len(), 1, "{phase:?}");
    assert_eq!(phase.entries[0].uses, 0, "{phase:?}");
    assert!(phase.entries[0].size > 0, "{phase:?}");
}

fn assert_used(phase: &PhaseOutput, result: &str) {
    assert_eq!(phase.events, USED, "{phase:?}");
    assert_eq!(phase.result, result, "{phase:?}");
    assert_eq!(phase.entries.len(), 1, "{phase:?}");
    assert_eq!(phase.entries[0].uses, 1, "{phase:?}");
}

fn code_cache_dir(profile: &Path) -> PathBuf {
    profile.join("code-cache")
}

fn entry_files(profile: &Path) -> Vec<PathBuf> {
    fs::read_dir(code_cache_dir(profile))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jsc"))
        .collect()
}

/// The first load stores the script's stencil; a restart loads it from the cache and runs the
/// script as compiling it would have, functions' text included.
fn test_warm_start_uses_the_cache() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    let cold = run_phase(profile.path(), url, &[]);
    assert_stored(&cold, "\"v1:41\"");
    assert_eq!(cold.entries[0].site, "http://localhost");
    assert_eq!(cold.entries[0].top_level_site, "http://localhost");
    assert_eq!(cold.source, ANSWER);

    let warm = run_phase(profile.path(), url, &[]);
    assert_used(&warm, "\"v1:41\"");
    assert_eq!(warm.source, ANSWER);
    server.server.close();
}

/// A page of a local file uses the cache too, under the site `file://`.
fn test_warm_start_uses_the_cache_for_local_files() {
    let pages = tempfile::tempdir().unwrap();
    fs::write(pages.path().join("lib.js"), script("v1")).unwrap();
    fs::write(
        pages.path().join("index.html"),
        "<!doctype html><script src='lib.js'></script>",
    )
    .unwrap();
    let profile = tempfile::tempdir().unwrap();
    let url = format!("file://{}", pages.path().join("index.html").display());

    let cold = run_phase(profile.path(), &url, &[]);
    assert_stored(&cold, "\"v1:41\"");
    assert_eq!(cold.entries[0].site, "file://");
    assert_eq!(cold.entries[0].top_level_site, "file://");

    let warm = run_phase(profile.path(), &url, &[]);
    assert_used(&warm, "\"v1:41\"");
}

/// A cache primed before any load makes the first load of a local page use it.
fn test_primed_cache_is_used_by_the_first_load() {
    let pages = tempfile::tempdir().unwrap();
    fs::write(pages.path().join("lib.js"), script("v1")).unwrap();
    fs::write(
        pages.path().join("index.html"),
        "<!doctype html><script src='lib.js'></script>",
    )
    .unwrap();
    let profile = tempfile::tempdir().unwrap();
    let url = format!("file://{}", pages.path().join("index.html").display());

    let first = run_phase(profile.path(), &url, &["--prime=file"]);
    assert!(first.primed[0].starts_with("Stored"), "{first:?}");
    assert_used(&first, "\"v1:41\"");
    assert_eq!(first.source, ANSWER);
}

/// An entry primed with other bytes than the page gets is replaced by the first load.
fn test_primed_entry_for_other_bytes_is_replaced() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    let first = run_phase(profile.path(), url, &["--prime=v0"]);
    assert!(first.primed[0].starts_with("Stored"), "{first:?}");
    assert_eq!(
        first.events,
        [
            "load:fallback reason=mismatch",
            "load:source",
            "diskcache:register",
            "diskcache:encoded"
        ],
        "{first:?}"
    );
    assert_eq!(first.result, "\"v1:41\"");

    assert_used(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    server.server.close();
}

/// A module script is cached like a classic script.
fn test_warm_start_uses_the_cache_for_modules() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url_on_host("localhost", "/module");

    let cold = run_phase(profile.path(), &url, &[]);
    assert_stored(&cold, "\"v1:41\"");

    let warm = run_phase(profile.path(), &url, &[]);
    assert_used(&warm, "\"v1:41\"");

    // The same script as a classic script is compiled differently, so it is not used for it.
    let classic_url = server.url_on_host("localhost", "/module-as-classic");
    let classic = run_phase(profile.path(), &classic_url, &[]);
    assert_eq!(
        classic.events,
        [
            "load:fallback reason=mismatch",
            "load:source",
            "diskcache:register",
            "diskcache:encoded"
        ],
        "{classic:?}"
    );
    server.server.close();
}

/// The same with a multiprocess browser, where script runs in content processes and the cache
/// in the main process.
fn test_warm_start_uses_the_cache_multiprocess() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    let cold = run_phase(profile.path(), url, &["--multiprocess"]);
    assert_stored(&cold, "\"v1:41\"");

    let warm = run_phase(profile.path(), url, &["--multiprocess"]);
    assert_used(&warm, "\"v1:41\"");
    server.server.close();
}

/// The same with the entries read on a thread of the cache.
fn test_warm_start_uses_the_cache_with_a_reader_thread() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    let cold = run_phase(profile.path(), url, &["--reader-thread"]);
    assert_stored(&cold, "\"v1:41\"");

    let warm = run_phase(profile.path(), url, &["--reader-thread"]);
    assert_used(&warm, "\"v1:41\"");
    server.server.close();
}

/// A script that the HTTP cache serves on a restart can arrive faster than the bytecode cache
/// answers if a thread of the cache reads the entry, and must still be loaded from it.
fn test_warm_start_with_the_script_in_the_http_cache() {
    warm_start_with_the_script_in_the_http_cache(&["--http-cache", "--lookup-delay=10"]);
    warm_start_with_the_script_in_the_http_cache(&[
        "--http-cache",
        "--lookup-delay=10",
        "--reader-thread",
    ]);
}

fn warm_start_with_the_script_in_the_http_cache(warm_flags: &[&str]) {
    let server = TestServer::start();
    server.set_cache_control("max-age=3600");
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    let cold = run_phase(profile.path(), url, &["--http-cache"]);
    assert_stored(&cold, "\"v1:41\"");
    assert_eq!(server.take_script_requests(), 1);

    let warm = run_phase(profile.path(), url, warm_flags);
    assert_eq!(
        server.take_script_requests(),
        0,
        "the HTTP cache served the script"
    );
    assert_used(&warm, "\"v1:41\"");
    server.server.close();
}

/// If the cache answers too late, the script is compiled from its source and the entry is left
/// alone. An answer can only be late if the entry is read on a thread of the cache: otherwise
/// the lookup is answered on the script thread while it asks.
fn test_late_answer_compiles_from_source() {
    for mode in ["--reader-thread", "--multiprocess"] {
        late_answer_compiles_from_source(mode);
    }
}

fn late_answer_compiles_from_source(mode: &str) {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");

    let late = run_phase(profile.path(), url, &[mode, "--lookup-delay=500"]);
    assert_eq!(
        late.events,
        [
            "load:source reason=late",
            "diskcache:register",
            "diskcache:giveup"
        ],
        "{late:?}"
    );
    assert_eq!(late.result, "\"v1:41\"");
    assert_eq!(late.entries.len(), 1, "{late:?}");

    assert_used(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    server.server.close();
}

/// A script that changed, even to one of the same length, is compiled from its source, and its
/// new stencil replaces the old one.
fn test_changed_script_replaces_the_entry() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");

    server.set_script("v2");
    let changed = run_phase(profile.path(), url, &[]);
    assert_eq!(
        changed.events,
        [
            "load:fallback reason=mismatch",
            "load:source",
            "diskcache:register",
            "diskcache:encoded"
        ],
        "{changed:?}"
    );
    assert_eq!(changed.result, "\"v2:41\"");
    assert_eq!(changed.entries.len(), 1, "{changed:?}");

    assert_used(&run_phase(profile.path(), url, &[]), "\"v2:41\"");
    server.server.close();
}

/// A damaged entry is never decoded: the script is compiled from source and stored again.
fn test_corrupt_entry_is_replaced() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");

    let files = entry_files(profile.path());
    assert_eq!(files.len(), 1);
    let mut bytes = fs::read(&files[0]).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&files[0], bytes).unwrap();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    assert_used(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    server.server.close();
}

/// A cache written by another build of Servo is emptied.
fn test_other_build_empties_the_cache() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");

    fs::write(
        code_cache_dir(profile.path()).join("stamp"),
        b"another build",
    )
    .unwrap();
    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    assert_used(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    server.server.close();
}

/// A stencil larger than the cache's limit for an entry is not sent to it, and with SpiderMonkey,
/// whose stencils contain the source, a script whose source alone is larger is not encoded.
fn test_too_large_script_is_not_stored() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();
    let source_length = script("v1").len() as u64;
    let encoded_too_large = ["load:source", "diskcache:register", "diskcache:toolarge"];

    // An eighth of the budget, between the source and its stencil.
    let budget = format!("--cache-size={}", 8 * source_length + 8);
    let phase = run_phase(profile.path(), url, &[&budget]);
    assert_eq!(phase.events, encoded_too_large, "{phase:?}");
    assert_eq!(phase.result, "\"v1:41\"");
    assert!(phase.entries.is_empty(), "{phase:?}");

    let budget = format!("--cache-size={}", 4 * source_length);
    let phase = run_phase(profile.path(), url, &[&budget]);
    let source_too_large: &[&str] = if cfg!(feature = "js-quickjs") {
        &encoded_too_large
    } else {
        &["diskcache:disabled reason=toolarge"]
    };
    assert_eq!(phase.events, source_too_large, "{phase:?}");
    assert_eq!(phase.result, "\"v1:41\"");
    assert!(phase.entries.is_empty(), "{phase:?}");
    server.server.close();
}

/// A script whose response may not be stored is not cached: its stencil contains its source.
fn test_no_store_script_is_not_cached() {
    let server = TestServer::start();
    server.set_cache_control("no-store");
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    for _ in 0..2 {
        let phase = run_phase(profile.path(), url, &[]);
        assert_eq!(
            phase.events,
            ["diskcache:disabled reason=policy"],
            "{phase:?}"
        );
        assert_eq!(phase.result, "\"v1:41\"");
        assert!(phase.entries.is_empty(), "{phase:?}");
    }
    server.server.close();
}

/// Clearing the caches removes the stored stencils.
fn test_clear_cache_removes_entries() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    assert_stored(&run_phase(profile.path(), url, &["--clear"]), "\"v1:41\"");
    assert_used(&run_phase(profile.path(), url, &[]), "\"v1:41\"");
    server.server.close();
}

/// The same script is cached separately for each top-level site that loads it.
/// A navigation that is redirected to another site stays in the event loop of the first site.
/// In a content process, its document must not use that site's entries.
fn test_cross_site_redirect_only_uses_the_cache_without_content_processes() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url_on_host("a.test", "/to-b");

    for _ in 0..2 {
        let phase = run_phase(profile.path(), &url, &["--hosts", "--multiprocess"]);
        assert_eq!(
            phase.events,
            ["diskcache:disabled reason=site"],
            "{phase:?}"
        );
        assert_eq!(phase.result, "\"v1:41\"");
        assert!(phase.entries.is_empty(), "{phase:?}");
    }

    let single = run_phase(profile.path(), &url, &["--hosts"]);
    assert_stored(&single, "\"v1:41\"");
    assert_eq!(single.entries[0].site, "http://a.test");
    assert_eq!(single.entries[0].top_level_site, "http://b.test");
    server.server.close();
}

/// A script that was cached and then comes with `no-store` loses its entry, which contains
/// the source of the earlier response.
fn test_no_store_response_removes_the_entry() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let url = server.url.as_str();

    assert_stored(&run_phase(profile.path(), url, &[]), "\"v1:41\"");

    server.set_cache_control("no-store");
    let phase = run_phase(profile.path(), url, &[]);
    assert_eq!(
        phase.events,
        ["diskcache:disabled reason=policy"],
        "{phase:?}"
    );
    assert_eq!(phase.result, "\"v1:41\"");
    assert!(phase.entries.is_empty(), "{phase:?}");
    server.server.close();
}

/// Encoding waits for the script thread to be idle, but a page that never lets it be idle still
/// gets its scripts encoded once they have waited for `js_code_cache_encode_idle_wait_ms`.
fn test_busy_page_is_encoded_after_the_idle_wait() {
    let server = TestServer::start();
    let url = server.url_on_host("localhost", "/busy");

    let profile = tempfile::tempdir().unwrap();
    let waiting = run_phase(profile.path(), &url, &["--idle-wait=60000", "--wait=2000"]);
    assert_eq!(
        waiting.events,
        ["load:source", "diskcache:register"],
        "{waiting:?}"
    );
    assert_eq!(waiting.result, "\"v1:41\"");
    assert!(waiting.entries.is_empty(), "{waiting:?}");

    let profile = tempfile::tempdir().unwrap();
    let bounded = run_phase(profile.path(), &url, &["--idle-wait=200"]);
    assert_stored(&bounded, "\"v1:41\"");
    server.server.close();
}

fn test_entries_are_partitioned_by_top_level_site() {
    let server = TestServer::start();
    let profile = tempfile::tempdir().unwrap();
    let a = server.url_on_host("a.test", "/cross-site");
    let b = server.url_on_host("b.test", "/cross-site");

    let first = run_phase(profile.path(), &a, &["--hosts"]);
    assert_stored(&first, "\"v1:41\"");
    assert_eq!(first.entries[0].site, "http://a.test");
    assert_eq!(first.entries[0].top_level_site, "http://a.test");

    let other_site = run_phase(profile.path(), &b, &["--hosts"]);
    assert_eq!(other_site.events, STORED, "{other_site:?}");
    assert_eq!(other_site.entries.len(), 2, "{other_site:?}");

    let again = run_phase(profile.path(), &a, &["--hosts"]);
    assert_eq!(again.events, USED, "{again:?}");
    server.server.close();
}

/// A phase: see [`run_phase`].
fn phase(dir: PathBuf, url: String, flags: &[String]) {
    let flag = |name: &str| flags.iter().any(|flag| flag == name);
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut opts = Opts::default();
        opts.multiprocess = flag("--multiprocess");
        opts.code_cache_dir = Some(code_cache_dir(&dir));
        if flag("--http-cache") {
            opts.http_cache_dir = Some(dir.join("http-cache"));
        }
        let mut preferences = Preferences::default();
        preferences.network_http_proxy_uri = String::new();
        preferences.network_https_proxy_uri = String::new();
        preferences.js_code_cache_trace = true;
        preferences.js_code_cache_encode_delay_ms = 0;
        preferences.js_code_cache_reader_thread = flag("--reader-thread");
        preferences.js_code_cache_testing_lookup_delay_ms = flags
            .iter()
            .find_map(|flag| flag.strip_prefix("--lookup-delay="))
            .map_or(0, |delay| delay.parse().unwrap());
        if let Some(size) = flags
            .iter()
            .find_map(|flag| flag.strip_prefix("--cache-size="))
        {
            preferences.js_code_cache_size = size.parse().unwrap();
        }
        if let Some(wait) = flags
            .iter()
            .find_map(|flag| flag.strip_prefix("--idle-wait="))
        {
            preferences.js_code_cache_encode_idle_wait_ms = wait.parse().unwrap();
        }
        builder.opts(opts).preferences(preferences)
    });
    // After Servo is built: the host table reads its options.
    if flag("--hosts") {
        let loopback = "127.0.0.1".parse().unwrap();
        replace_host_table(HashMap::from([
            ("a.test".to_owned(), loopback),
            ("b.test".to_owned(), loopback),
        ]));
    }
    if flag("--clear") {
        servo_test.servo().network_manager().clear_cache();
    }
    if let Some(version) = flags.iter().find_map(|flag| flag.strip_prefix("--prime=")) {
        let script = CodeCachePrimeScript {
            url: url::Url::parse(&url).unwrap().join("lib.js").unwrap(),
            body: (version != "file").then(|| script(version).into_bytes()),
        };
        let primed = Arc::new(Mutex::new(None));
        let primed_clone = primed.clone();
        servo_test
            .servo()
            .prime_code_cache(vec![script], move |outcomes| {
                *primed_clone.lock().unwrap() = Some(outcomes);
            });
        servo_test.spin(|| primed.lock().unwrap().is_none());
        for (_, outcome) in primed.lock().unwrap().take().unwrap() {
            println!("{OUTPUT}\tprime\t{outcome}");
        }
    }

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url::Url::parse(&url).unwrap())
        .build();
    let result = match evaluate_javascript(&servo_test, webview.clone(), "window.result") {
        Ok(JSValue::String(result)) => format!("{result:?}"),
        other => format!("{other:?}"),
    };
    println!("{OUTPUT}\tresult\t{result}");
    let source = match evaluate_javascript(&servo_test, webview.clone(), "answer.toString()") {
        Ok(JSValue::String(source)) => source,
        other => format!("{other:?}"),
    };
    println!("{OUTPUT}\tsource\t{source}");

    let events = || -> Vec<String> {
        delegate
            .console_messages
            .borrow()
            .iter()
            .filter_map(|(_, message)| message.strip_prefix("code-cache event:"))
            .filter_map(|message| message.rsplit_once(" url:"))
            .filter(|(_, url)| url.ends_with("/lib.js"))
            .map(|(event, _)| event.to_owned())
            .collect()
    };
    let wait = flags
        .iter()
        .find_map(|flag| flag.strip_prefix("--wait="))
        .map_or(20_000, |wait| wait.parse().unwrap());
    let deadline = Instant::now() + Duration::from_millis(wait);
    servo_test.spin(|| {
        Instant::now() < deadline &&
            !events()
                .iter()
                .any(|event| FINAL_EVENTS.contains(&event.as_str()))
    });
    for event in events() {
        println!("{OUTPUT}\tevent\t{event}");
    }

    // The cache lists its entries after the stores it has received, but in multiprocess mode
    // they may arrive after this request for its entries.
    let mut entries = servo_test.servo().network_manager().code_cache_entries();
    loop {
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(100));
        let again = servo_test.servo().network_manager().code_cache_entries();
        let settled = again.len() == entries.len() &&
            again
                .iter()
                .zip(&entries)
                .all(|(a, b)| (a.size, a.uses) == (b.size, b.uses));
        entries = again;
        if settled || Instant::now() > deadline {
            break;
        }
    }
    for entry in entries {
        println!(
            "{OUTPUT}\tentry\t{}\t{}\t{}\t{}",
            entry.site, entry.top_level_site, entry.size, entry.uses
        );
    }

    if flag("--http-cache") {
        servo_test
            .servo()
            .network_manager()
            .notify_application_backgrounded();
    }
}

const TESTS: &[(&str, fn())] = &[
    (
        "test_warm_start_uses_the_cache",
        test_warm_start_uses_the_cache,
    ),
    (
        "test_warm_start_uses_the_cache_for_local_files",
        test_warm_start_uses_the_cache_for_local_files,
    ),
    (
        "test_primed_cache_is_used_by_the_first_load",
        test_primed_cache_is_used_by_the_first_load,
    ),
    (
        "test_primed_entry_for_other_bytes_is_replaced",
        test_primed_entry_for_other_bytes_is_replaced,
    ),
    (
        "test_warm_start_uses_the_cache_for_modules",
        test_warm_start_uses_the_cache_for_modules,
    ),
    (
        "test_warm_start_uses_the_cache_multiprocess",
        test_warm_start_uses_the_cache_multiprocess,
    ),
    (
        "test_warm_start_uses_the_cache_with_a_reader_thread",
        test_warm_start_uses_the_cache_with_a_reader_thread,
    ),
    (
        "test_warm_start_with_the_script_in_the_http_cache",
        test_warm_start_with_the_script_in_the_http_cache,
    ),
    (
        "test_late_answer_compiles_from_source",
        test_late_answer_compiles_from_source,
    ),
    (
        "test_changed_script_replaces_the_entry",
        test_changed_script_replaces_the_entry,
    ),
    (
        "test_corrupt_entry_is_replaced",
        test_corrupt_entry_is_replaced,
    ),
    (
        "test_other_build_empties_the_cache",
        test_other_build_empties_the_cache,
    ),
    (
        "test_too_large_script_is_not_stored",
        test_too_large_script_is_not_stored,
    ),
    (
        "test_no_store_script_is_not_cached",
        test_no_store_script_is_not_cached,
    ),
    (
        "test_clear_cache_removes_entries",
        test_clear_cache_removes_entries,
    ),
    (
        "test_cross_site_redirect_only_uses_the_cache_without_content_processes",
        test_cross_site_redirect_only_uses_the_cache_without_content_processes,
    ),
    (
        "test_no_store_response_removes_the_entry",
        test_no_store_response_removes_the_entry,
    ),
    (
        "test_busy_page_is_encoded_after_the_idle_wait",
        test_busy_page_is_encoded_after_the_idle_wait,
    ),
    (
        "test_entries_are_partitioned_by_top_level_site",
        test_entries_are_partitioned_by_top_level_site,
    ),
];

fn main() {
    let args: Vec<String> = env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--content-process") {
        return run_content_process(args[index + 1].clone());
    }
    if let Some(index) = args.iter().position(|arg| arg == PHASE) {
        return phase(
            PathBuf::from(&args[index + 1]),
            args[index + 2].clone(),
            &args[index + 3..],
        );
    }

    // See nextest custom test harness requirements:
    // <https://nexte.st/docs/design/custom-test-harnesses/>
    if args.iter().any(|arg| arg == "--ignored") {
        return;
    }
    if args.iter().any(|arg| arg == "--list") {
        for (name, _) in TESTS {
            println!("{name}: test");
        }
        return;
    }
    let exact = args.iter().any(|arg| arg == "--exact");
    let filters: Vec<_> = args[1..]
        .iter()
        .filter(|arg| !arg.starts_with("--"))
        .collect();
    for (name, test) in TESTS {
        let selected = filters.iter().any(|filter| {
            if exact {
                name == filter
            } else {
                name.contains(filter.as_str())
            }
        });
        if filters.is_empty() || selected {
            println!("running {name}");
            test();
        }
    }
}
