/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::os::raw::c_char;
use std::ptr;

use mozjs::glue::{DecodeStencil_C, EncodeStencil_C, FreeTranscodeBuffer, SetBuildId};
use mozjs::jsapi::already_AddRefed;
use mozjs::jsapi::JS::{CollectDelazificationsResult, Stencil, TranscodeResult};
use mozjs::jsapi::{
    AbortCollectingDelazifications, BuildIdCharVector, InstantiateOptions, JSContext,
    OnNewGlobalHookOption, SetProcessBuildIdOp,
};
use mozjs::jsval::UndefinedValue;
use mozjs::realm::AutoRealm;
use mozjs::rooted;
use mozjs::rust::wrappers2::{
    CompileGlobalScriptToStencil, InstantiateGlobalStencil, JS_ExecuteScript, JS_NewGlobalObject,
    StartCollectingDelazifications,
};
use mozjs::rust::{
    evaluate_script, transform_str_to_source_text, CompileOptionsWrapper, JSEngine, RealmOptions,
    Runtime, Stencil as OwnedStencil, SIMPLE_GLOBAL_CLASS,
};

const SOURCE: &str = "function inner(a) { return a * 2; }\n\
                      function unused(b) { return b + 1; }\n\
                      inner(21);\n";

unsafe extern "C" fn this_build(build_id: *mut BuildIdCharVector) -> bool {
    let id = b"stencil-transcode-test";
    unsafe { SetBuildId(build_id, id.as_ptr() as *const c_char, id.len()) }
}

unsafe extern "C" fn other_build(build_id: *mut BuildIdCharVector) -> bool {
    let id = b"another-build";
    unsafe { SetBuildId(build_id, id.as_ptr() as *const c_char, id.len()) }
}

fn instantiate_options(options: &CompileOptionsWrapper) -> InstantiateOptions {
    let base = unsafe { &(*options.ptr)._base };
    InstantiateOptions {
        skipFilenameValidation: base.skipFilenameValidation_,
        hideScriptFromDebugger: base.hideScriptFromDebugger_,
        deferDebugMetadata: base.deferDebugMetadata_,
        eagerDelazificationStrategy_: base.eagerDelazificationStrategy_,
        eagerBaselineStrategy_: base.eagerBaselineStrategy_,
    }
}

fn encode(cx: *mut JSContext, stencil: *mut Stencil) -> Result<Vec<u8>, TranscodeResult> {
    let mut data = ptr::null_mut();
    let mut len = 0;
    let result = unsafe { EncodeStencil_C(cx, stencil, &mut data, &mut len) };
    if result != TranscodeResult::Ok {
        return Err(result);
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    unsafe { FreeTranscodeBuffer(data, len) };
    Ok(bytes)
}

/// Copies `bytes` into a 4-byte aligned buffer, as the decoder requires.
fn aligned(bytes: &[u8]) -> Vec<u32> {
    let mut words = vec![0u32; bytes.len().div_ceil(4)];
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), words.as_mut_ptr() as *mut u8, bytes.len()) };
    words
}

fn decode(
    cx: *mut JSContext,
    options: &CompileOptionsWrapper,
    bytes: &[u8],
) -> Result<OwnedStencil, TranscodeResult> {
    let words = aligned(bytes);
    let mut stencil: *mut Stencil = ptr::null_mut();
    let result = unsafe {
        DecodeStencil_C(
            cx,
            options.ptr,
            words.as_ptr() as *const u8,
            bytes.len(),
            &mut stencil,
        )
    };
    if result != TranscodeResult::Ok {
        assert!(stencil.is_null());
        return Err(result);
    }
    Ok(unsafe {
        OwnedStencil::from_raw(already_AddRefed {
            _phantom_0: Default::default(),
            mRawPtr: stencil,
        })
    })
}

#[test]
#[cfg_attr(target_arch = "wasm32", ignore)]
fn stencil_round_trip_keeps_delazifications() {
    let engine = JSEngine::init().unwrap();
    let mut runtime = Runtime::new(engine.handle());
    unsafe { SetProcessBuildIdOp(Some(this_build)) };
    let context = runtime.cx();

    unsafe {
        rooted!(&in(context) let global = JS_NewGlobalObject(
            context,
            &SIMPLE_GLOBAL_CLASS,
            ptr::null_mut(),
            OnNewGlobalHookOption::FireOnNewGlobalHook,
            &*RealmOptions::default(),
        ));
        let mut realm = AutoRealm::new_from_handle(context, global.handle());
        let context = &mut realm;

        let options =
            CompileOptionsWrapper::new(context, c"https://example.com/a.js".to_owned(), 1);
        let mut source = transform_str_to_source_text(SOURCE);
        let stencil = OwnedStencil::from_raw(CompileGlobalScriptToStencil(
            context,
            options.ptr,
            &mut source,
        ));
        assert!(!stencil.is_null());

        rooted!(&in(context) let script = InstantiateGlobalStencil(
            context,
            &instantiate_options(&options),
            *stencil,
            ptr::null_mut(),
        ));
        assert!(!script.is_null());

        let mut collecting = CollectDelazificationsResult::NotSupported;
        assert!(StartCollectingDelazifications(
            context,
            script.handle(),
            *stencil,
            &mut collecting,
        ));
        assert_eq!(collecting, CollectDelazificationsResult::NewlyStarted);

        let raw_cx = context.raw_cx();
        let before_run = encode(raw_cx, *stencil).expect("encode before running");

        rooted!(&in(context) let mut rval = UndefinedValue());
        assert!(JS_ExecuteScript(
            context,
            script.handle(),
            rval.handle_mut()
        ));
        assert_eq!(rval.get().to_int32(), 42);

        AbortCollectingDelazifications(script.get());
        let after_run = encode(raw_cx, *stencil).expect("encode after running");
        assert!(
            after_run.len() > before_run.len(),
            "the encoding carries inner()'s bytecode: {} vs {} bytes",
            after_run.len(),
            before_run.len()
        );

        // A decoded stencil runs like the compiled one, in a fresh global.
        let decoded = decode(raw_cx, &options, &after_run).expect("decode");
        rooted!(&in(context) let global2 = JS_NewGlobalObject(
            context,
            &SIMPLE_GLOBAL_CLASS,
            ptr::null_mut(),
            OnNewGlobalHookOption::FireOnNewGlobalHook,
            &*RealmOptions::default(),
        ));
        let mut realm2 = AutoRealm::new_from_handle(context, global2.handle());
        let context = &mut realm2;
        rooted!(&in(context) let script2 = InstantiateGlobalStencil(
            context,
            &instantiate_options(&options),
            *decoded,
            ptr::null_mut(),
        ));
        assert!(!script2.is_null());
        rooted!(&in(context) let mut rval2 = UndefinedValue());
        assert!(JS_ExecuteScript(
            context,
            script2.handle(),
            rval2.handle_mut()
        ));
        assert_eq!(rval2.get().to_int32(), 42);

        // The source text travels with the stencil.
        rooted!(&in(context) let mut text = UndefinedValue());
        let eval_options = CompileOptionsWrapper::new(context, c"check".to_owned(), 1);
        assert!(evaluate_script(
            context,
            global2.handle(),
            "inner.toString() === 'function inner(a) { return a * 2; }'",
            text.handle_mut(),
            eval_options,
        )
        .is_ok());
        assert!(text.get().to_boolean());

        // The delazifications survive the round trip.
        let raw_cx = context.raw_cx();
        let reencoded = encode(raw_cx, *decoded).expect("re-encode");
        assert_eq!(reencoded.len(), after_run.len());

        // Truncated data is rejected, not misread.
        assert_eq!(
            decode(raw_cx, &options, &after_run[..after_run.len() / 2]).err(),
            Some(TranscodeResult::Failure_BadDecode)
        );

        // Data from another build is rejected.
        SetProcessBuildIdOp(Some(other_build));
        assert_eq!(
            decode(raw_cx, &options, &after_run).err(),
            Some(TranscodeResult::Failure_BadBuildId)
        );
        SetProcessBuildIdOp(Some(this_build));
    }
}
