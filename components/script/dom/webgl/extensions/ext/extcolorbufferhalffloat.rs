/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use super::{WebGLExtension, WebGLExtensionAvailability, WebGLExtensions};
use crate::dom::bindings::codegen::Bindings::WebGL2RenderingContextBinding::WebGL2RenderingContextConstants as constants;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::webgl::webglrenderingcontext::WebGLRenderingContext;

/// Half-float internal formats this extension makes color-renderable in WebGL 2; RGB16F is not
/// one of them.
pub(crate) const WEBGL2_COLOR_RENDERABLE_FORMATS: &[u32] =
    &[constants::R16F, constants::RG16F, constants::RGBA16F];

/// Half-float internal formats this extension makes color-renderable in WebGL 1: RGBA16F_EXT,
/// and RGB16F_EXT, which the extension makes optional.
pub(crate) const WEBGL1_COLOR_RENDERABLE_FORMATS: &[u32] = &[constants::RGBA16F, constants::RGB16F];

#[dom_struct]
pub(crate) struct EXTColorBufferHalfFloat {
    reflector_: Reflector,
}

impl EXTColorBufferHalfFloat {
    fn new_inherited() -> EXTColorBufferHalfFloat {
        Self {
            reflector_: Reflector::new(),
        }
    }
}

impl WebGLExtension for EXTColorBufferHalfFloat {
    type Extension = EXTColorBufferHalfFloat;
    fn new(cx: &mut JSContext, ctx: &WebGLRenderingContext) -> DomRoot<EXTColorBufferHalfFloat> {
        reflect_dom_object(cx, Box::new(Self::new_inherited()), &*ctx.global())
    }

    fn availability() -> WebGLExtensionAvailability {
        WebGLExtensionAvailability::All
    }

    fn is_supported(ext: &WebGLExtensions) -> bool {
        ext.float_color_buffer_policy().half_float_available
    }

    fn enable(_ext: &WebGLExtensions) {}

    fn name() -> &'static str {
        "EXT_color_buffer_half_float"
    }
}
