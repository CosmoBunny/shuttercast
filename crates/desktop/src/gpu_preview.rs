//! GPU preview in Slint's own OpenGL context (docs/V2_PLAN.md §2).
//!
//! `BorrowedOpenGLTextureBuilder` wraps a `GL_TEXTURE_2D` RGBA texture created
//! during `Window::set_rendering_notifier` (`BeforeRendering`, `NativeOpenGL`).
//! The decoder thread still produces packed RGBA bytes, but the UI uploads them
//! into one persistent GL texture instead of allocating a new
//! `SharedPixelBuffer` + Slint texture per frame. Software renderers and any
//! non-OpenGL `GraphicsAPI` fall back to `SharedPixelBuffer` (G10/GPU gate).

use std::ffi::{CStr, c_int, c_uint, c_void};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use slint::{
    BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, ComponentHandle, GraphicsAPI, Image,
    RenderingState, Rgba8Pixel, SetRenderingNotifierError, SharedPixelBuffer,
};

use crate::AppWindow;
use crate::pipeline::{PreviewFrame, PreviewSlot};

const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE_BINDING_2D: c_uint = 0x8069;
const GL_UNPACK_ALIGNMENT: c_uint = 0x0CF5;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_LINEAR: c_int = 0x2601;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_RENDERER: c_uint = 0x1F01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewBackend {
    Gpu,
    Cpu,
}

/// Pure selection rule shared by the runtime and unit tests.
pub fn backend_for(
    registration: Result<(), SetRenderingNotifierError>,
    native_opengl: bool,
) -> PreviewBackend {
    match registration {
        Ok(()) if native_opengl => PreviewBackend::Gpu,
        _ => PreviewBackend::Cpu,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadKind {
    Allocate,
    Resize,
    Reuse,
}

fn upload_plan(current: Option<(u32, u32)>, next: (u32, u32)) -> UploadKind {
    match current {
        None => UploadKind::Allocate,
        Some(dims) if dims == next => UploadKind::Reuse,
        Some(_) => UploadKind::Resize,
    }
}

/// CPU fallback: packed RGBA bytes -> `slint::Image` via `SharedPixelBuffer`.
pub fn cpu_frame_to_image(frame: &PreviewFrame) -> Image {
    let buffer =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&frame.data, frame.width, frame.height);
    Image::from_rgba8(buffer)
}

struct GlFunctions {
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    tex_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    tex_sub_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    tex_parameter_i32: unsafe extern "C" fn(c_uint, c_uint, c_int),
    pixel_store_i32: unsafe extern "C" fn(c_uint, c_int),
    get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    get_string: unsafe extern "C" fn(c_uint) -> *const c_void,
}

impl GlFunctions {
    /// Loads GL symbols from the `GraphicsAPI::NativeOpenGL` resolver.
    fn load(get_proc_address: &dyn Fn(&CStr) -> *const c_void) -> Option<Self> {
        fn symbol<T>(get_proc_address: &dyn Fn(&CStr) -> *const c_void, name: &CStr) -> Option<T> {
            let ptr = get_proc_address(name);
            // GL entry points are C function pointers, pointer-sized on all targets.
            (!ptr.is_null()).then(|| unsafe { std::mem::transmute_copy::<*const c_void, T>(&ptr) })
        }
        Some(Self {
            gen_textures: symbol(get_proc_address, c"glGenTextures")?,
            delete_textures: symbol(get_proc_address, c"glDeleteTextures")?,
            bind_texture: symbol(get_proc_address, c"glBindTexture")?,
            tex_image_2d: symbol(get_proc_address, c"glTexImage2D")?,
            tex_sub_image_2d: symbol(get_proc_address, c"glTexSubImage2D")?,
            tex_parameter_i32: symbol(get_proc_address, c"glTexParameteri")?,
            pixel_store_i32: symbol(get_proc_address, c"glPixelStorei")?,
            get_integerv: symbol(get_proc_address, c"glGetIntegerv")?,
            get_string: symbol(get_proc_address, c"glGetString")?,
        })
    }

    fn renderer(&self) -> String {
        let pointer = unsafe { (self.get_string)(GL_RENDERER) };
        if pointer.is_null() {
            return "unknown OpenGL renderer".into();
        }
        // SAFETY: GL_RENDERER returns a NUL-terminated string owned by the driver.
        let name = unsafe { CStr::from_ptr(pointer.cast()) };
        name.to_string_lossy().into_owned()
    }
}

/// Number of rotating GL textures. Slint compares `Image` values for equality;
/// reusing one texture id for every frame makes `set_frame` a no-op and the
/// compositor only repaints on unrelated property changes. Rotating 3 ids makes
/// every frame a distinct image while still reusing texture storage.
const GPU_TEXTURES: usize = 3;

struct GpuPreview {
    gl: GlFunctions,
    textures: [Option<(c_uint, u32, u32)>; GPU_TEXTURES],
    next: usize,
}

impl GpuPreview {
    fn upload(&mut self, frame: &PreviewFrame) -> Option<Image> {
        let expected = frame.width as usize * frame.height as usize * 4;
        if frame.width == 0 || frame.height == 0 || frame.data.len() != expected {
            return None;
        }
        let gl = &self.gl;
        let slot = self.next % GPU_TEXTURES;
        self.next = self.next.wrapping_add(1);
        let mut previous_binding: c_int = 0;
        let mut previous_unpack = 4;
        unsafe {
            (gl.get_integerv)(GL_TEXTURE_BINDING_2D, &mut previous_binding);
            (gl.get_integerv)(GL_UNPACK_ALIGNMENT, &mut previous_unpack);
            (gl.pixel_store_i32)(GL_UNPACK_ALIGNMENT, 1);

            let id = match self.textures[slot] {
                None => {
                    let mut id = 0;
                    (gl.gen_textures)(1, &mut id);
                    (gl.bind_texture)(GL_TEXTURE_2D, id);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                    id
                }
                Some((id, _, _)) => {
                    (gl.bind_texture)(GL_TEXTURE_2D, id);
                    id
                }
            };
            let current = self.textures[slot].map(|(_, w, h)| (w, h));
            let data = frame.data.as_ptr().cast();
            match upload_plan(current, (frame.width, frame.height)) {
                UploadKind::Allocate | UploadKind::Resize => (gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as c_int,
                    frame.width as c_int,
                    frame.height as c_int,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    data,
                ),
                UploadKind::Reuse => (gl.tex_sub_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    0,
                    0,
                    frame.width as c_int,
                    frame.height as c_int,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    data,
                ),
            }
            self.textures[slot] = Some((id, frame.width, frame.height));

            (gl.pixel_store_i32)(GL_UNPACK_ALIGNMENT, previous_unpack);
            (gl.bind_texture)(GL_TEXTURE_2D, previous_binding as c_uint);

            Some(
                BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(
                    NonZeroU32::new(id)?,
                    (frame.width, frame.height).into(),
                )
                .origin(BorrowedOpenGLTextureOrigin::TopLeft)
                .build(),
            )
        }
    }

    /// Called on `RenderingTeardown` while Slint's GL context is still current.
    fn teardown(&mut self) {
        for slot in &mut self.textures {
            if let Some((id, _, _)) = slot.take() {
                unsafe { (self.gl.delete_textures)(1, &id) };
            }
        }
        self.next = 0;
    }
}

/// Installs the rendering notifier on the Slint window. `gpu_active` is true
/// only while a native GL texture is live; otherwise `app::frame_tick` uses
/// the `SharedPixelBuffer` path.
pub fn install_preview_notifier(ui: &AppWindow, preview: PreviewSlot, gpu_active: Arc<AtomicBool>) {
    let weak = ui.as_weak();
    let registered = Arc::new(AtomicBool::new(false));
    let registration_ok = registered.clone();
    let mut gpu: Option<GpuPreview> = None;
    let result = ui.window().set_rendering_notifier(move |state, api| {
        let native_opengl = matches!(api, GraphicsAPI::NativeOpenGL { .. });
        let registration = if registration_ok.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(SetRenderingNotifierError::Unsupported)
        };
        if backend_for(registration, native_opengl) != PreviewBackend::Gpu {
            return;
        }
        let GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
            return;
        };
        match state {
            RenderingState::RenderingSetup => match GlFunctions::load(get_proc_address) {
                Some(gl) => {
                    let renderer = gl.renderer();
                    let software = {
                        let lower = renderer.to_ascii_lowercase();
                        lower.contains("llvmpipe")
                            || lower.contains("softpipe")
                            || lower.contains("swrast")
                            || lower.contains("software")
                    };
                    if software {
                        tracing::warn!(%renderer, "preview OpenGL renderer is software");
                    } else {
                        tracing::info!(%renderer, "GPU preview renderer ready");
                    }
                    gpu = Some(GpuPreview {
                        gl,
                        textures: [None; GPU_TEXTURES],
                        next: 0,
                    });
                    // Claim preview ownership immediately: otherwise frame_tick's
                    // CPU fallback races BeforeRendering for every queued frame
                    // and can keep the app on software uploads indefinitely.
                    gpu_active.store(true, Ordering::Relaxed);
                }
                None => gpu_active.store(false, Ordering::Relaxed),
            },
            RenderingState::BeforeRendering => {
                let Some(gl) = gpu.as_mut() else {
                    return;
                };
                // One frame per redraw: take() pops the front of the playout
                // queue and gates only the very first frame (initial cushion).
                let Some(frame) = preview.take() else {
                    return;
                };
                let Some(image) = gl.upload(&frame) else {
                    return;
                };
                if let Some(ui) = weak.upgrade() {
                    tracing::debug!(
                        width = frame.width,
                        height = frame.height,
                        bytes = frame.data.len(),
                        "gpu preview uploaded"
                    );
                    ui.set_frame(image);
                    ui.set_resolution(frame.stream_resolution().into());
                }
            }
            RenderingState::RenderingTeardown => {
                if let Some(gl) = gpu.as_mut() {
                    gl.teardown();
                }
                gpu_active.store(false, Ordering::Relaxed);
            }
            _ => {}
        }
    });
    registered.store(result.is_ok(), Ordering::Relaxed);
    match result {
        Ok(()) => tracing::debug!("GPU preview notifier installed"),
        Err(err) => tracing::info!(%err, "GPU preview unavailable, using RGBA SharedPixelBuffer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_preview_falls_back_without_native_opengl_or_notifier() {
        assert_eq!(
            backend_for(Ok(()), true),
            PreviewBackend::Gpu,
            "OpenGL notifier selects the borrowed texture path"
        );
        assert_eq!(
            backend_for(Err(SetRenderingNotifierError::Unsupported), true),
            PreviewBackend::Cpu,
            "software renderer rejects the notifier"
        );
        assert_eq!(
            backend_for(Err(SetRenderingNotifierError::AlreadySet), true),
            PreviewBackend::Cpu
        );
        assert_eq!(
            backend_for(Ok(()), false),
            PreviewBackend::Cpu,
            "non-OpenGL graphics API must use SharedPixelBuffer"
        );
    }

    #[test]
    fn texture_upload_reuses_dimensions_and_reallocates_on_resize() {
        assert_eq!(upload_plan(None, (640, 360)), UploadKind::Allocate);
        assert_eq!(upload_plan(Some((640, 360)), (640, 360)), UploadKind::Reuse);
        assert_eq!(
            upload_plan(Some((640, 360)), (1280, 720)),
            UploadKind::Resize
        );
    }
}
