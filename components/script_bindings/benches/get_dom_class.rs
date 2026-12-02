/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Measures the generated EventTarget::type_id lookup on warm QuickJS objects.

mod support;

use std::cell::Cell;
use std::hint::black_box;
use std::ptr;

use criterion::{Criterion, criterion_group, criterion_main};
use js::jsapi::{JSObject, OnNewGlobalHookOption};
use js::quickjs::{JS_IsDomStub, JS_NewDomStub};
use js::realm::AutoRealm;
use js::rooted;
use js::rust::wrappers2::{JS_NewGlobalObject, JS_NewObjectWithGivenProto};
use js::rust::{JSEngine, RealmOptions, Runtime, SIMPLE_GLOBAL_CLASS};
use script_bindings::codegen::InheritTypes::EventTargetTypeId;
use script_bindings::conversions::get_dom_class;
use script_bindings::reflector::{MutDomObject, Reflector};
use support::EVENT_TARGET_CLASS;

fn type_id(reflector: &Reflector) -> &'static EventTargetTypeId {
    // SAFETY: Both benchmark reflectors hold live objects of EVENT_TARGET_CLASS.
    unsafe {
        &get_dom_class(reflector.rootable().get())
            .unwrap()
            .type_id
            .eventtarget
    }
}

fn bench(c: &mut Criterion) {
    // The shim reads only the class pointer at offset zero of the stub's DOM pointer.
    // With no class hooks, this stand-in for the Reflector header is never read as a full
    // Rust DOM object. It outlives the runtime, including stub finalization.
    let stub_header = Cell::new(ptr::from_ref(&EVENT_TARGET_CLASS.base));
    let engine = JSEngine::init().unwrap();
    let mut runtime = Runtime::new(engine.handle());
    let cx = runtime.cx();

    // SAFETY: Both objects are created and rooted in the same live realm. The class and
    // the stub header outlive both roots and the runtime.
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
        rooted!(&in(cx) let null_proto = ptr::null_mut::<JSObject>());
        rooted!(&in(cx) let object = JS_NewObjectWithGivenProto(
            cx, &EVENT_TARGET_CLASS.base, null_proto.handle(),
        ));
        rooted!(&in(cx) let stub = JS_NewDomStub(
            cx,
            &EVENT_TARGET_CLASS.base,
            stub_header.as_ptr().cast(),
        ));
        assert!(!stub.get().is_null() && JS_IsDomStub(stub.get()));
        assert!(!object.get().is_null() && !JS_IsDomStub(object.get()));

        let stub_reflector = Reflector::new();
        let object_reflector = Reflector::new();
        stub_reflector.init_reflector_without_associated_memory(stub.get());
        object_reflector.init_reflector_without_associated_memory(object.get());
        assert_eq!(type_id(&stub_reflector), &EventTargetTypeId::EventTarget);
        assert!(ptr::eq(
            type_id(&stub_reflector),
            type_id(&object_reflector)
        ));

        let mut group = c.benchmark_group("get_dom_class");
        for (name, reflector) in [
            ("JSDomStub", &stub_reflector),
            ("JSObject", &object_reflector),
        ] {
            group.bench_function(name, |b| {
                b.iter(|| black_box(type_id(black_box(reflector))))
            });
        }
        group.finish();
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
