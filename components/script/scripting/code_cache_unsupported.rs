/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The interface of `code_cache` for JavaScript engines that cannot encode their compiled
//! scripts: no script is ever fetched for the cache, so all are compiled from source.

use std::borrow::Cow;
use std::ffi::CStr;
use std::time::Duration;

use encoding_rs::Encoding;
use js::context::JSContext;
use js::jsapi::{JSObject, JSTracer};
use js::rust::CompileOptionsWrapper;
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use net_traits::Metadata;
use script_bindings::trace::RootedTraceableBox;
use servo_url::ServoUrl;

use crate::dom::bindings::trace::JSTraceable;
use crate::dom::document::Document;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::scripting::fetching_options::ScriptFetchOptions;
use crate::scripting::script_execution::{ClassicScript, ScriptOptions};

pub(crate) const CODE_CACHE_DEADLINE: Duration = Duration::from_secs(30);

pub(crate) enum CodeCacheFetch {}

impl CodeCacheFetch {
    pub(crate) fn start(_: &Window, _: &Metadata) -> Option<CodeCacheFetch> {
        None
    }

    pub(crate) fn process_chunk(&mut self, _: &[u8]) {
        match *self {}
    }
}

pub(crate) enum PendingEncode {}

#[expect(unsafe_code)]
unsafe impl JSTraceable for PendingEncode {
    unsafe fn trace(&self, _: *mut JSTracer) {
        match *self {}
    }
}

impl MallocSizeOf for PendingEncode {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        match *self {}
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn create_a_classic_script(
    _: &mut JSContext,
    _: &GlobalScope,
    _: &Document,
    fetch: CodeCacheFetch,
    _: &'static Encoding,
    _: Cow<'_, str>,
    _: ServoUrl,
    _: ScriptOptions,
    _: ScriptFetchOptions,
    _: Option<&'static CStr>,
) -> RootedTraceableBox<ClassicScript> {
    match fetch {}
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn compile_module(
    _: &mut JSContext,
    _: &GlobalScope,
    _: &Document,
    fetch: CodeCacheFetch,
    _: &str,
    _: &ServoUrl,
    _: &CompileOptionsWrapper,
    _: Option<&'static CStr>,
    _: u32,
) -> Option<*mut JSObject> {
    match fetch {}
}

pub(crate) fn encode(_: &mut JSContext, _: &GlobalScope, pending: &[PendingEncode]) {
    if let Some(pending) = pending.first() {
        match *pending {}
    }
}
