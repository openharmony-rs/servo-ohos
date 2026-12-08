/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ptr;

use js::JSCLASS_IS_DOMJSCLASS;
use js::jsapi::{JSCLASS_RESERVED_SLOTS_SHIFT, JSClass};
#[cfg(all(feature = "js-quickjs", feature = "lazy-binding"))]
use js::rust::wrappers2::GetRealmObjectPrototype;
use script_bindings::codegen::Globals::Globals;
use script_bindings::codegen::InheritTypes::{EventTargetTypeId, TopTypeId};
use script_bindings::codegen::PrototypeList::{ID, MAX_PROTO_CHAIN_LENGTH};
use script_bindings::utils::{DOMClass, DOMJSClass};

pub(crate) static EVENT_TARGET_CLASS: DOMJSClass = DOMJSClass {
    base: JSClass {
        name: c"BenchEventTarget".as_ptr(),
        // A materialized DOM object stores its reflector in reserved slot zero.
        flags: JSCLASS_IS_DOMJSCLASS | (1 << JSCLASS_RESERVED_SLOTS_SHIFT),
        cOps: ptr::null(),
        spec: ptr::null(),
        ext: ptr::null(),
        oOps: ptr::null(),
    },
    dom_class: DOMClass {
        interface_chain: [ID::EventTarget; MAX_PROTO_CHAIN_LENGTH],
        depth: 0,
        type_id: TopTypeId {
            eventtarget: EventTargetTypeId::EventTarget,
        },
        malloc_size_of: |_, _| 0,
        global: Globals::empty(),
        // Reuse the realm's initialized prototype, as for an interface with a warm prototype.
        #[cfg(all(feature = "js-quickjs", feature = "lazy-binding"))]
        proto_object_fn: |cx, _, mut proto| proto.set(unsafe { GetRealmObjectPrototype(cx) }),
        #[cfg(all(feature = "js-quickjs", feature = "lazy-binding"))]
        has_legacy_unforgeable_members: false,
    },
};
