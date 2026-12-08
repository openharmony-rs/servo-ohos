/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Compares the steady-state and first-access costs of converting DOM objects to JS values.

mod support;

use std::cell::Cell;
use std::hint::black_box;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsapi::OnNewGlobalHookOption;
use js::jsval::{ObjectValue, UndefinedValue};
use js::quickjs::{
    AutoreleasePoolScope, JS_IsDomStub, JS_NewDomStub, release_object, retain_object,
};
use js::realm::AutoRealm;
use js::rooted;
use js::rust::wrappers2::{GetRealmObjectPrototype, JS_NewGlobalObject};
use js::rust::{
    JSEngine, MutableHandleValue, RealmOptions, Runtime, SIMPLE_GLOBAL_CLASS, maybe_wrap_value,
};
use script_bindings::reflector::{MutDomObject, Reflector};
use script_bindings::utils::DOMJSClass;
use support::EVENT_TARGET_CLASS;

/// The body of Reflector::to_jsval with the materialization check removed.
fn to_jsval_without_check(reflector: &Reflector, cx: &mut JSContext, mut rval: MutableHandleValue) {
    let obj = reflector.get_jsobject().get();
    assert!(!obj.is_null());
    rval.set(ObjectValue(obj));
    maybe_wrap_value(cx, rval);
}

// Owns the backing Rust allocations until all of the stub pool references have been drained.
struct StubBatch {
    pool: Option<AutoreleasePoolScope>,
    reflectors: Vec<NonNull<Reflector>>,
}

impl StubBatch {
    fn new(cx: &mut JSContext, count: usize) -> Self {
        let mut batch = Self {
            // SAFETY: This scope is dropped on the current runtime, before the backing
            // reflectors. The caller clears the output root before dropping the batch.
            pool: Some(unsafe { AutoreleasePoolScope::new() }),
            reflectors: Vec::with_capacity(count),
        };
        for _ in 0..count {
            let dom_ptr = Box::into_raw(Box::new(Reflector::new()));
            // SAFETY: The QuickJS repr(C) Reflector starts with this Cell (the shim
            // relies on the same layout). The class and heap allocation outlive the stub.
            let stub = unsafe {
                (*dom_ptr.cast::<Cell<*const DOMJSClass>>()).set(&EVENT_TARGET_CLASS);
                JS_NewDomStub(cx, &EVENT_TARGET_CLASS.base, dom_ptr.cast())
            };
            if stub.is_null() {
                // SAFETY: No stub was created to hold this allocation's address.
                unsafe { drop(Box::from_raw(dom_ptr)) };
                panic!("failed to allocate benchmark stub");
            }
            // SAFETY: The stub is live in the autorelease pool. The extra reference models
            // a rooted DOM object, and materialization transfers it to the new JSObject.
            unsafe {
                (*dom_ptr).init_reflector_without_associated_memory(stub);
                retain_object(stub);
            }
            batch.reflectors.push(NonNull::new(dom_ptr).unwrap());
        }
        batch
    }
}

impl Drop for StubBatch {
    fn drop(&mut self) {
        for reflector in &self.reflectors {
            // SAFETY: Every entry owns a live Reflector and one reference to its current object.
            unsafe { release_object(reflector.as_ref().rootable().get()) };
        }
        drop(self.pool.take());
        for reflector in &self.reflectors {
            // SAFETY: The pool has released the stubs and every entry came from Box::into_raw.
            unsafe { drop(Box::from_raw(reflector.as_ptr())) };
        }
    }
}

fn bench(c: &mut Criterion) {
    let engine = JSEngine::init().unwrap();
    let mut runtime = Runtime::new(engine.handle());
    let cx = runtime.cx();

    // SAFETY: All JS values and reflectors are local to this live runtime and realm.
    unsafe {
        rooted!(&in(cx) let global = JS_NewGlobalObject(
            cx,
            &SIMPLE_GLOBAL_CLASS,
            ptr::null_mut(),
            OnNewGlobalHookOption::FireOnNewGlobalHook,
            &*RealmOptions::default(),
        ));
        assert!(!global.get().is_null());
        let mut realm = AutoRealm::new_from_handle(cx, global.handle());
        let cx = &mut *realm;
        assert!(!GetRealmObjectPrototype(cx).is_null());
        let ready = StubBatch::new(cx, 1);
        let reflector = ready.reflectors[0].as_ref();
        rooted!(&in(cx) let mut rval = UndefinedValue());

        assert!(JS_IsDomStub(reflector.rootable().get()));
        reflector.to_jsval(cx, rval.handle_mut());
        let object = reflector.rootable().get();
        assert!(!JS_IsDomStub(object));
        assert_eq!(rval.get().to_object(), object);
        reflector.to_jsval(cx, rval.handle_mut());
        assert_eq!(rval.get().to_object(), object);
        to_jsval_without_check(reflector, cx, rval.handle_mut());
        assert_eq!(rval.get().to_object(), object);

        let mut group = c.benchmark_group("to_jsval");
        group.bench_function("JSObject_without_check", |b| {
            b.iter(|| to_jsval_without_check(black_box(reflector), cx, rval.handle_mut()));
        });
        group.bench_function("JSObject_with_check", |b| {
            b.iter(|| black_box(reflector).to_jsval(cx, rval.handle_mut()));
        });
        group.bench_function("JSDomStub_first_access", |b| {
            b.iter_custom(|iterations| {
                let mut elapsed = Duration::ZERO;
                let mut remaining = iterations;
                while remaining > 0 {
                    let count = remaining.min(128);
                    let batch = StubBatch::new(cx, count as usize);
                    rval.set(UndefinedValue());
                    let start = Instant::now();
                    for reflector in &batch.reflectors {
                        black_box(reflector.as_ref()).to_jsval(cx, rval.handle_mut());
                    }
                    elapsed += start.elapsed();
                    rval.set(UndefinedValue());
                    remaining -= count;
                }
                elapsed
            });
        });
        group.finish();
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
