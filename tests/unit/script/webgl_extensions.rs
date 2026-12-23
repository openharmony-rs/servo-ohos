/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use script::test::webgl::{
    EnabledFloatExtensions, FloatColorBufferPolicy, FloatColorBufferSupport, GlType, HALF_FLOAT,
    HALF_FLOAT_OES, R11F_G11F_B10F, R16F, R32F, RG16F, RG32F, RGB16F, RGBA16F, RGBA32F,
    WebGLVersion, effective_type, float_color_buffer_policy, supported_extensions,
};
use style::thread_state::{self, ThreadState};

#[test]
fn webgl2_half_float_upload_on_gles_with_oes_texture_half_float() {
    thread_state::initialize(ThreadState::SCRIPT);
    let type_ = effective_type(
        WebGLVersion::WebGL2,
        GlType::Gles,
        "GL_OES_texture_half_float",
        HALF_FLOAT_OES,
    );
    assert_eq!(type_, HALF_FLOAT);
}

const HALF_FLOAT_FORMATS: &[u32] = &[R16F, RG16F, RGBA16F];
const FLOAT_FORMATS: &[u32] = &[R16F, RG16F, RGBA16F, R32F, RG32F, RGBA32F, R11F_G11F_B10F];

/// A GL implementation that renders to `textures` as textures and to `renderbuffers` as
/// renderbuffers.
fn support(textures: &[u32], renderbuffers: &[u32]) -> FloatColorBufferSupport {
    let mut support = FloatColorBufferSupport::default();
    for &format in textures {
        support.set(format, true, false);
    }
    for &format in renderbuffers {
        support.set(format, false, true);
    }
    support
}

/// A GL implementation that renders to every float format, such as desktop GL 3.0.
fn renders_to_everything() -> FloatColorBufferSupport {
    let all = [FLOAT_FORMATS, &[RGB16F]].concat();
    support(&all, &all)
}

/// An OpenGL ES 3.0 implementation with only GL_EXT_color_buffer_half_float, which renders to
/// the three half-float formats, and to RGB16F textures.
fn renders_to_half_floats() -> FloatColorBufferSupport {
    support(&[R16F, RG16F, RGB16F, RGBA16F], HALF_FLOAT_FORMATS)
}

fn enabled(
    half_float_textures: bool,
    half_float_color_buffers: bool,
    float_color_buffers: bool,
) -> EnabledFloatExtensions {
    EnabledFloatExtensions {
        half_float_textures,
        half_float_color_buffers,
        float_color_buffers,
    }
}

fn webgl2(
    support: FloatColorBufferSupport,
    enabled: EnabledFloatExtensions,
) -> FloatColorBufferPolicy {
    float_color_buffer_policy(support, WebGLVersion::WebGL2, true, true, enabled)
}

fn webgl1(
    support: FloatColorBufferSupport,
    is_gles: bool,
    enabled: EnabledFloatExtensions,
) -> FloatColorBufferPolicy {
    float_color_buffer_policy(support, WebGLVersion::WebGL1, is_gles, true, enabled)
}

#[test]
fn webgl2_policy_with_every_float_format() {
    let none = webgl2(renders_to_everything(), enabled(false, false, false));
    assert!(none.float_available && none.half_float_available);
    assert!(none.webgl2_formats.is_empty());
    let half = webgl2(renders_to_everything(), enabled(false, true, false));
    assert_eq!(half.webgl2_formats, HALF_FLOAT_FORMATS);
    let float = webgl2(renders_to_everything(), enabled(false, false, true));
    assert_eq!(float.webgl2_formats, FLOAT_FORMATS);
    // The enabled set decides, whichever extension was enabled first.
    let both = webgl2(renders_to_everything(), enabled(false, true, true));
    assert_eq!(both.webgl2_formats, FLOAT_FORMATS);
    // OES_texture_half_float does not exist in WebGL 2.
    let oes = webgl2(renders_to_everything(), enabled(true, false, false));
    assert!(oes.webgl2_formats.is_empty());
    for policy in [none, half, float, both, oes] {
        assert!(policy.webgl1_half_float_texture_formats.is_empty());
        assert!(!policy.webgl1_half_float_renderbuffers);
    }
}

#[test]
fn webgl2_policy_with_only_half_float_formats() {
    let policy = webgl2(renders_to_half_floats(), enabled(false, true, false));
    assert!(policy.half_float_available);
    assert!(!policy.float_available);
    assert_eq!(policy.webgl2_formats, HALF_FLOAT_FORMATS);
    // A float extension that was not offered does not add formats.
    let policy = webgl2(renders_to_half_floats(), enabled(false, true, true));
    assert_eq!(policy.webgl2_formats, HALF_FLOAT_FORMATS);
}

#[test]
fn webgl2_policy_without_every_half_float_format() {
    // GL_EXT_color_buffer_half_float only promises one renderable format.
    let only_rgba = support(&[RGBA16F], &[RGBA16F]);
    let policy = webgl2(only_rgba, enabled(false, true, false));
    assert!(!policy.half_float_available);
    assert!(!policy.float_available);
    assert!(policy.webgl2_formats.is_empty());
}

#[test]
fn webgl2_policy_without_renderbuffers() {
    let textures_only = support(&[FLOAT_FORMATS, &[RGB16F]].concat(), &[]);
    let policy = webgl2(textures_only, enabled(false, true, true));
    assert!(!policy.half_float_available);
    assert!(!policy.float_available);
    assert!(policy.webgl2_formats.is_empty());
}

#[test]
fn webgl2_policy_without_one_float_format() {
    let without_packed = support(&FLOAT_FORMATS[..6], &FLOAT_FORMATS[..6]);
    let policy = webgl2(without_packed, enabled(false, true, true));
    assert!(policy.half_float_available);
    assert!(!policy.float_available);
    assert_eq!(policy.webgl2_formats, HALF_FLOAT_FORMATS);
}

#[test]
fn webgl2_policy_when_nothing_renders() {
    let policy = webgl2(
        FloatColorBufferSupport::default(),
        enabled(false, true, true),
    );
    assert_eq!(policy, FloatColorBufferPolicy::default());
}

#[test]
fn webgl1_policy_on_desktop_gl() {
    let none = webgl1(renders_to_everything(), false, enabled(false, false, false));
    assert!(none.half_float_available);
    assert!(!none.float_available);
    assert!(none.webgl1_half_float_texture_formats.is_empty());
    assert!(!none.webgl1_half_float_renderbuffers);
    // Explicitly, and implicitly through OES_texture_half_float.
    for enabled in [
        enabled(false, true, false),
        enabled(true, false, false),
        enabled(true, true, false),
    ] {
        let policy = webgl1(renders_to_everything(), false, enabled);
        assert_eq!(policy.webgl1_half_float_texture_formats, [RGBA16F, RGB16F]);
        assert!(policy.webgl1_half_float_renderbuffers);
        assert!(policy.webgl2_formats.is_empty());
    }
}

#[test]
fn webgl1_policy_on_desktop_gl_without_rgb16f() {
    let without_rgb = support(&[RGBA16F], &[RGBA16F]);
    let policy = webgl1(without_rgb, false, enabled(true, false, false));
    assert_eq!(policy.webgl1_half_float_texture_formats, [RGBA16F]);
}

#[test]
fn webgl1_policy_on_gles() {
    // RGB16F, which the extension makes optional, is not offered on OpenGL ES.
    let policy = webgl1(renders_to_everything(), true, enabled(true, false, false));
    assert_eq!(policy.webgl1_half_float_texture_formats, [RGBA16F]);
    let policy = webgl1(renders_to_half_floats(), true, enabled(false, true, false));
    assert_eq!(policy.webgl1_half_float_texture_formats, [RGBA16F]);
}

#[test]
fn webgl1_policy_without_half_float_textures() {
    let policy = float_color_buffer_policy(
        renders_to_everything(),
        WebGLVersion::WebGL1,
        false,
        false,
        enabled(false, false, false),
    );
    assert!(!policy.half_float_available);
}

#[test]
fn webgl1_policy_when_rgba16f_does_not_render() {
    // A texture without a renderbuffer is not enough, and nothing becomes renderable through
    // OES_texture_half_float; renderbufferStorage still accepts the two formats, as it did
    // before the formats were measured, but they are never complete.
    for support in [
        support(&[RGBA16F, RGB16F], &[]),
        FloatColorBufferSupport::default(),
    ] {
        let policy = webgl1(support, false, enabled(true, false, false));
        assert!(!policy.half_float_available);
        assert!(policy.webgl1_half_float_texture_formats.is_empty());
        assert!(policy.webgl1_half_float_renderbuffers);
    }
}

const HALF_FLOAT_TEXTURES: &str = "OES_texture_half_float";
const HALF_FLOAT_COLOR_BUFFERS: &str = "EXT_color_buffer_half_float";
const FLOAT_COLOR_BUFFERS: &str = "EXT_color_buffer_float";

/// Returns which of the half-float texture and the float and half-float color buffer extensions
/// a WebGL 1 and a WebGL 2 context offer on the given GL implementation.
fn float_extensions(
    api_type: GlType,
    float_color_buffers: FloatColorBufferSupport,
    gl_extensions: &str,
) -> [Vec<&'static str>; 2] {
    thread_state::initialize(ThreadState::SCRIPT);
    [WebGLVersion::WebGL1, WebGLVersion::WebGL2].map(|webgl_version| {
        let supported =
            supported_extensions(webgl_version, api_type, float_color_buffers, gl_extensions);
        [
            HALF_FLOAT_TEXTURES,
            HALF_FLOAT_COLOR_BUFFERS,
            FLOAT_COLOR_BUFFERS,
        ]
        .into_iter()
        .filter(|name| supported.contains(name))
        .collect()
    })
}

#[test]
fn float_color_buffers_on_desktop_gl() {
    let [webgl1, webgl2] = float_extensions(
        GlType::Gl,
        renders_to_everything(),
        "GL_ARB_half_float_pixel GL_ARB_texture_float",
    );
    assert_eq!(webgl1, [HALF_FLOAT_TEXTURES, HALF_FLOAT_COLOR_BUFFERS]);
    assert_eq!(webgl2, [HALF_FLOAT_COLOR_BUFFERS, FLOAT_COLOR_BUFFERS]);
}

#[test]
fn float_color_buffers_on_desktop_gl_that_renders_to_no_float_format() {
    let [webgl1, webgl2] = float_extensions(
        GlType::Gl,
        FloatColorBufferSupport::default(),
        "GL_ARB_half_float_pixel",
    );
    assert_eq!(webgl1, [HALF_FLOAT_TEXTURES]);
    assert!(webgl2.is_empty());
}

#[test]
fn float_color_buffers_on_gles_with_half_float_color_buffers() {
    let [webgl1, webgl2] = float_extensions(
        GlType::Gles,
        renders_to_half_floats(),
        "GL_OES_texture_half_float GL_EXT_color_buffer_half_float",
    );
    assert_eq!(webgl1, [HALF_FLOAT_TEXTURES, HALF_FLOAT_COLOR_BUFFERS]);
    assert_eq!(webgl2, [HALF_FLOAT_COLOR_BUFFERS]);
}

#[test]
fn float_color_buffers_on_gles_with_only_rgba16f() {
    let [webgl1, webgl2] = float_extensions(
        GlType::Gles,
        support(&[RGBA16F], &[RGBA16F]),
        "GL_OES_texture_half_float GL_EXT_color_buffer_half_float",
    );
    assert_eq!(webgl1, [HALF_FLOAT_TEXTURES, HALF_FLOAT_COLOR_BUFFERS]);
    assert!(webgl2.is_empty());
}

#[test]
fn float_color_buffers_on_gles_that_renders_to_no_float_format() {
    let [webgl1, webgl2] = float_extensions(
        GlType::Gles,
        FloatColorBufferSupport::default(),
        "GL_OES_texture_half_float",
    );
    assert_eq!(webgl1, [HALF_FLOAT_TEXTURES]);
    assert!(webgl2.is_empty());
}

#[test]
fn float_color_buffers_on_gles_without_half_float_textures() {
    let [webgl1, webgl2] = float_extensions(GlType::Gles, renders_to_everything(), "");
    // WebGL 1 has no half-float textures without one of their extensions.
    assert!(webgl1.is_empty());
    assert_eq!(webgl2, [HALF_FLOAT_COLOR_BUFFERS, FLOAT_COLOR_BUFFERS]);
}
