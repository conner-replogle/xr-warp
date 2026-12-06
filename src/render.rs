//! Draws the space (EGL + OpenGL ES 3) from the head pose, and stamps each frame's top two rows with
//! that pose (host render: the glasses late-warp it to the newest pose and correct for the lenses
//! themselves).
//!
//! Two places the frames go (`Target`), everything else shared:
//! - layer: a full-screen wlr-layer-shell overlay on the glasses' Hyprland monitor; paced by
//!   eglSwapBuffers (swap interval 1).
//! - lease: the glasses' connector leased from Hyprland (`wp_drm_lease_v1`, see `lease`) and driven
//!   here through KMS: an EGL window surface on a GBM surface, each frame's buffer put on the
//!   leased CRTC's primary plane by an atomic page flip (`kms`). Paced by the flip events: `wait_frame`
//!   returns when the last frame went on screen, so the pose is taken right after a vblank. No
//!   compositor in the path, and the glasses are no Hyprland output at all.
//!
//! What it draws each frame is handed over whole (`Scene`): the items (each a captured output on its
//! patch of the sphere, with soft rounded corners), their chrome while arranging (a hairline outline,
//! thicker in an L at each corner, as xreal-spatial-desk), and painted pictures (`ui::Sprite`: names,
//! the menu, the cursor). GPU state is kept per item and per picture, by name, and made or dropped as
//! they come and go.

use crate::capture::{Dmabuf, Shared};
use crate::hostrender;
use crate::kms::{Card, Kms};
use crate::lease::Lease;
use crate::ui::Sprite;
use anyhow::{bail, Context, Result};
use drm::control::{framebuffer, Device as _, FbCmd2Flags};
use glam::{DMat4, DQuat};
use glow::HasContext;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::{Arc, Mutex};
use wayland_client::protocol::{wl_compositor, wl_output, wl_region, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as layer_shell, zwlr_layer_surface_v1 as layer_surface};

#[link(name = "wayland-egl")]
extern "C" {
    fn wl_egl_window_create(surface: *mut c_void, width: i32, height: i32) -> *mut c_void;
    fn wl_egl_window_destroy(window: *mut c_void);
}

/// One output in the space: the angles it spans (degrees; yaw right +, pitch up +) and its pictures.
pub struct Item {
    /// Its output's name: the renderer's key for it.
    pub name: String,
    pub yaw: (f64, f64),
    pub pitch: (f64, f64),
    pub curved: bool,
    pub source: Arc<Mutex<Shared>>,
    /// Corner radius, degrees.
    pub radius: f64,
    /// Drawn black (an empty display: its caption is a sprite over it).
    pub blank: bool,
    /// 0..1: dimmed (a dragged item's place) or full.
    pub alpha: f32,
    /// The part of the source to show (x, y, w, h pixels): a window cut out of the shared output.
    pub crop: Option<(u32, u32, u32, u32)>,
}

/// An item's outline while arranging: around (yaw, pitch), `width` degrees wide, thicker in an L at
/// each corner.
#[derive(Clone, Copy)]
pub struct Chrome {
    pub yaw: (f64, f64),
    pub pitch: (f64, f64),
    pub curved: bool,
    pub radius: f64,
    pub width: f64,
    pub corner_width: f64,
    pub corner_len: f64,
    pub color: [f32; 4],
}

#[derive(Default)]
pub struct Scene {
    pub items: Vec<Item>,
    pub chrome: Vec<Chrome>,
    /// Drawn last, in order.
    pub sprites: Vec<Sprite>,
}

#[derive(Default)]
struct WlState {
    compositor: Option<wl_compositor::WlCompositor>,
    layer_shell: Option<layer_shell::ZwlrLayerShellV1>,
    outputs: Vec<(wl_output::WlOutput, String)>,
    configured: Option<(u32, u32)>,
    closed: bool,
}

const VS: &str = r#"#version 300 es
layout(location = 0) in vec3 pos;
layout(location = 1) in vec2 uv;
uniform mat4 mvp;
out vec2 v_uv;
void main() { gl_Position = mvp * vec4(pos, 1.0); v_uv = uv; }
"#;

const FS: &str = r#"#version 300 es
precision highp float;
in vec2 v_uv;
uniform sampler2D tex;
// 0 placeholder, 1 R G B A in memory, 2 B G R A in memory, 3 chrome, 4 sprite (premultiplied), 5 blank
uniform int mode;
uniform vec2 size;      // the item's size, degrees (chrome: the item's, the patch grown by `grow`)
uniform float radius;   // corner radius, degrees
uniform float grow;     // chrome: how far the patch reaches past the item, degrees
uniform vec3 line;      // chrome: width, corner width, corner length (degrees)
uniform vec4 tint;      // chrome's colour; pictures: alpha in .a
out vec4 color;
float rounded(vec2 p, vec2 sz, float r) {
    vec2 q = abs(p - sz * 0.5) - (sz * 0.5 - r);
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}
void main() {
    if (mode == 4) {
        color = texture(tex, v_uv);
        return;
    }
    if (mode == 3) {
        vec2 p = v_uv * (size + 2.0 * grow) - grow;
        float d = rounded(p, size, radius);
        float px = max(fwidth(d), 1e-4);
        // Near a corner (within its length along both sides): the thicker L.
        vec2 e = min(p, size - p);
        float w = (e.x < line.z && e.y < line.z) ? line.y : line.x;
        float a = clamp(0.5 + d / px, 0.0, 1.0) * clamp(0.5 + (w - d) / px, 0.0, 1.0);
        color = vec4(tint.rgb * tint.a, tint.a) * a;
        return;
    }
    vec2 p = v_uv * size;
    float d = rounded(p, size, radius);
    float a = clamp(0.5 - d / max(fwidth(d), 1e-4), 0.0, 1.0) * tint.a;
    if (a <= 0.0) discard;
    vec3 c;
    if (mode == 5) {
        c = vec3(0.0);
    } else if (mode == 0) {
        // No picture yet: a calm dark panel (a display opening).
        c = vec3(0.075, 0.08, 0.095);
    } else {
        vec4 t = texture(tex, v_uv);
        c = mode == 2 ? t.bgr : t.rgb;
    }
    color = vec4(c * a, a);
}
"#;

/// An item's GPU side: its patch, its picture (mipmapped), the capture buffers imported.
struct GpuItem {
    vbo: glow::Buffer,
    vao: glow::VertexArray,
    count: i32,
    angles: ((f64, f64), (f64, f64), bool),
    tex: glow::Texture,
    size: (u32, u32),
    pool_gen: u64,
    has_picture: bool,
    rgba: bool,
    /// Framebuffer over `tex` level 0 (the GPU copy's target).
    mip_fbo: glow::Framebuffer,
    /// Each capture dmabuf imported once: id -> (image, texture over it, framebuffer over that).
    imports: HashMap<u64, (khronos_egl::Image, glow::Texture, glow::Framebuffer)>,
    seen: u64,
    /// The source frame and crop last taken.
    taken: (u64, Option<(u32, u32, u32, u32)>),
}

/// A painted picture's texture, kept while it's shown.
struct GpuSprite {
    tex: glow::Texture,
    seen: u64,
}

type ImageTargetFn = unsafe extern "system" fn(target: u32, image: *const c_void);

// EGL_EXT_image_dma_buf_import (+ _modifiers)
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: usize = 0x3271;
const PLANE_ATTRS: [[usize; 5]; 4] = [
    // fd, offset, pitch, modifier lo, modifier hi
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

/// Imports a capture dmabuf as a texture with a framebuffer over it (to copy from on the GPU).
unsafe fn import(
    egl: &khronos_egl::Instance<khronos_egl::Static>,
    display: khronos_egl::Display,
    gl: &glow::Context,
    target: ImageTargetFn,
    d: &Dmabuf,
) -> Result<(khronos_egl::Image, glow::Texture, glow::Framebuffer)> {
    let mut attrs: Vec<usize> = vec![
        khronos_egl::WIDTH as usize, d.width as usize,
        khronos_egl::HEIGHT as usize, d.height as usize,
        EGL_LINUX_DRM_FOURCC_EXT, d.fourcc as usize,
    ];
    for (i, (fd, offset, stride)) in d.planes.iter().enumerate().take(4) {
        let a = PLANE_ATTRS[i];
        attrs.extend_from_slice(&[a[0], fd.as_raw_fd() as usize, a[1], *offset as usize, a[2], *stride as usize]);
        if d.modifier != 0x00ff_ffff_ffff_ffff {
            attrs.extend_from_slice(&[a[3], (d.modifier & 0xffff_ffff) as usize, a[4], (d.modifier >> 32) as usize]);
        }
    }
    attrs.push(khronos_egl::NONE as usize);
    let image = egl
        .create_image(
            display,
            khronos_egl::Context::from_ptr(khronos_egl::NO_CONTEXT),
            EGL_LINUX_DMA_BUF_EXT,
            khronos_egl::ClientBuffer::from_ptr(std::ptr::null_mut()),
            &attrs,
        )
        .context("eglCreateImage (dmabuf)")?;
    // Drain any unrelated pre-existing GL error so it cannot falsely disable zero-copy.
    while gl.get_error() != glow::NO_ERROR {}
    let tex = match gl.create_texture() {
        Ok(t) => t,
        Err(e) => {
            let _ = egl.destroy_image(display, image);
            bail!("{e}");
        }
    };
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    target(glow::TEXTURE_2D, image.as_ptr());
    let fbo = match gl.create_framebuffer() {
        Ok(f) => f,
        Err(e) => {
            gl.delete_texture(tex);
            let _ = egl.destroy_image(display, image);
            bail!("{e}");
        }
    };
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
    gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0);
    let ok = gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    if !ok || gl.get_error() != glow::NO_ERROR {
        gl.delete_framebuffer(fbo);
        gl.delete_texture(tex);
        let _ = egl.destroy_image(display, image);
        bail!("the imported dmabuf can't be read as a framebuffer");
    }
    Ok((image, tex, fbo))
}

/// Where the frames go.
enum Target {
    Layer(Box<LayerTarget>),
    Lease(Box<LeaseTarget>),
}

/// A full-screen overlay on the glasses' Hyprland monitor.
struct LayerTarget {
    conn: Connection,
    queue: EventQueue<WlState>,
    st: WlState,
    surface: wl_surface::WlSurface,
    layer: layer_surface::ZwlrLayerSurfaceV1,
    wl_egl: *mut c_void,
}

/// The leased connector, driven through KMS.
struct LeaseTarget {
    kms: Kms,
    /// Buffers locked out of `surface`: the one on screen, and the one queued to flip (on screen at
    /// the next flip event, which frees the one before). Dropping a buffer gives it back to GBM.
    shown: Option<gbm::BufferObject<framebuffer::Handle>>,
    queued: Option<gbm::BufferObject<framebuffer::Handle>>,
    surface: gbm::Surface<framebuffer::Handle>,
    _gbm: gbm::Device<Card>,
    /// The CRTC runs (the first frame went through a full modeset).
    modeset: bool,
    /// Flips the kernel refused (each became a full commit).
    refused: u64,
    /// The last real vblank (CLOCK_MONOTONIC ns); the first flip after the modeset has none.
    last_vblank_ns: Option<u64>,
    /// Last time we polled the kernel's cached DRM connector status for physical disconnect.
    last_conn_check: std::time::Instant,
    /// True once the connector disconnected or the lease was revoked.
    disconnected: bool,
    lease: Lease,
}

/// The mode the leased glasses run: the panel's 16:10 size at 60 Hz. Host render takes 60 or 72 Hz
/// only (see `glasses_main`); the 1S's EDID offers 1920x1200 at 60, 90 and 120.
pub const LEASE_MODE: (u32, u32, u32) = (1920, 1200, 60);

/// How long a queued flip may take before the output counts as gone.
const FLIP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);

pub struct Renderer {
    target: Target,
    egl: khronos_egl::Instance<khronos_egl::Static>,
    display: khronos_egl::Display,
    egl_surface: khronos_egl::Surface,
    context: khronos_egl::Context,
    gl: glow::Context,
    program: glow::Program,
    u: Uniforms,
    msaa_fbo: glow::Framebuffer,
    msaa_rb: glow::Renderbuffer,
    resolve_fbo: glow::Framebuffer,
    resolve_tex: glow::Texture,
    record_fbo: glow::Framebuffer,
    record_tex: glow::Texture,
    pub width: u32,
    pub height: u32,
    items: HashMap<String, GpuItem>,
    sprites: HashMap<String, GpuSprite>,
    image_target: Option<ImageTargetFn>,
    anisotropic: bool,
    /// For chrome and sprites: one patch, refilled per draw using a reused CPU vertex buffer.
    scratch_vao: glow::VertexArray,
    scratch_vbo: glow::Buffer,
    scratch_buf: Vec<f32>,
    pub frame: u64,
    /// Frames copied out for a recording (`record`), while one runs.
    capture: Option<Capture>,
}

/// Frames for a recording: drawn (or copied from the glasses' frame) into `fbo` right way up, read into
/// a ring of pixel buffers, and handed over once the GPU has finished them, a couple of frames later.
struct Capture {
    size: (u32, u32),
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    slots: Vec<CaptureSlot>,
    next: usize,
}

struct CaptureSlot {
    pbo: glow::Buffer,
    /// A read in flight: its fence and the frame's time.
    pending: Option<(glow::Fence, u64)>,
}

const CAPTURE_SLOTS: usize = 3;

struct Uniforms {
    mvp: glow::UniformLocation,
    mode: glow::UniformLocation,
    size: glow::UniformLocation,
    radius: glow::UniformLocation,
    grow: glow::UniformLocation,
    line: glow::UniformLocation,
    tint: glow::UniformLocation,
}

/// 8-bit RGB, no alpha, a window surface, ES 3.
const CONFIG_ATTRS: [khronos_egl::Int; 13] = [
    khronos_egl::RED_SIZE, 8, khronos_egl::GREEN_SIZE, 8, khronos_egl::BLUE_SIZE, 8, khronos_egl::ALPHA_SIZE, 0,
    khronos_egl::SURFACE_TYPE, khronos_egl::WINDOW_BIT, khronos_egl::RENDERABLE_TYPE, khronos_egl::OPENGL_ES3_BIT, khronos_egl::NONE,
];

const DISTANCE: f64 = 1.5; // metres; the stable plane is at infinity, so only the angles matter
const SAMPLES: i32 = 4;

/// Cells across yaw for a curved vertical cylinder: about one per 1.5°, at least 4.
#[inline]
fn curve_cells(range: (f64, f64)) -> usize {
    (((range.1 - range.0).abs() / 1.5).ceil() as usize).clamp(4, 96)
}

/// Fills `out` with triangles of `(x, y, z, u, v)` for `space::Surface`:
/// - Flat (`!curved`): exact 1×1 quad (6 vertices).
/// - Curved (`curved`): vertical cylinder is linear in `v`, so `nx × 1` cells is geometrically exact.
fn mesh_into(yaw_range: (f64, f64), pitch_range: (f64, f64), curved: bool, out: &mut Vec<f32>) {
    let nx = if curved { curve_cells(yaw_range) } else { 1 };
    let surface = crate::space::Surface::new(yaw_range, pitch_range, curved);
    let vert = |i: usize, j: usize| -> [f32; 5] {
        let (u, v) = (i as f64 / nx as f64, j as f64);
        let p = surface.point(u, v) * DISTANCE;
        [p.x as f32, p.y as f32, p.z as f32, u as f32, v as f32]
    };
    out.clear();
    out.reserve(nx * 6 * 5);
    let mut left_top = vert(0, 0);
    let mut left_bot = vert(0, 1);
    for i in 0..nx {
        let right_top = vert(i + 1, 0);
        let right_bot = vert(i + 1, 1);
        out.extend_from_slice(&left_top);
        out.extend_from_slice(&right_top);
        out.extend_from_slice(&right_bot);
        out.extend_from_slice(&left_top);
        out.extend_from_slice(&right_bot);
        out.extend_from_slice(&left_bot);
        left_top = right_top;
        left_bot = right_bot;
    }
}

unsafe fn vertex_layout(gl: &glow::Context) {
    gl.enable_vertex_attrib_array(0);
    gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 20, 0);
    gl.enable_vertex_attrib_array(1);
    gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 20, 12);
}

unsafe fn mip_texture(gl: &glow::Context, anisotropic: bool) -> Result<glow::Texture> {
    let tex = gl.create_texture().map_err(anyhow::Error::msg)?;
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    // Mipmapped, trilinear + anisotropic: text stays steady under sub-pixel head motion.
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
    if anisotropic {
        gl.tex_parameter_f32(glow::TEXTURE_2D, glow::TEXTURE_MAX_ANISOTROPY_EXT, 8.0);
    }
    Ok(tex)
}

impl Renderer {
    pub fn new(output_name: &str) -> Result<Renderer> {
        let conn = Connection::connect_to_env().context("connecting to Wayland")?;
        let mut queue = conn.new_event_queue::<WlState>();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut st = WlState::default();
        queue.roundtrip(&mut st)?;
        queue.roundtrip(&mut st)?;
        let compositor = st.compositor.clone().context("no wl_compositor")?;
        let shell = st.layer_shell.clone().context("the compositor has no wlr-layer-shell")?;
        let output = st.outputs.iter().find(|(_, n)| n == output_name).map(|(o, _)| o.clone()).with_context(|| format!("no Wayland output {output_name}"))?;
        let surface = compositor.create_surface(&qh, ());
        let layer = shell.get_layer_surface(&surface, Some(&output), layer_shell::Layer::Overlay, "xr-warp".into(), &qh, ());
        use layer_surface::Anchor;
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(layer_surface::KeyboardInteractivity::None);
        // The pointer passes through: an empty input region.
        let region = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.commit();
        while st.configured.is_none() && !st.closed {
            queue.blocking_dispatch(&mut st)?;
        }
        let Some((width, height)) = st.configured else { bail!("the overlay on {output_name} was closed") };
        eprintln!("[render] drawing {width}x{height} on {output_name}");

        let egl = khronos_egl::Instance::new(khronos_egl::Static);
        let display = unsafe { egl.get_display(conn.backend().display_ptr() as *mut c_void) }.context("no EGL display")?;
        egl.initialize(display).context("eglInitialize")?;
        egl.bind_api(khronos_egl::OPENGL_ES_API)?;
        let config = egl.choose_first_config(display, &CONFIG_ATTRS)?.context("no 8-bit RGB EGL config")?;
        let context = egl.create_context(display, config, None, &[khronos_egl::CONTEXT_MAJOR_VERSION, 3, khronos_egl::NONE])?;
        let wl_egl = unsafe { wl_egl_window_create(surface.id().as_ptr() as *mut c_void, width as i32, height as i32) };
        if wl_egl.is_null() {
            let _ = egl.destroy_context(display, context);
            let _ = egl.terminate(display);
            bail!("wl_egl_window_create failed");
        }
        let egl_surface = match unsafe { egl.create_window_surface(display, config, wl_egl as khronos_egl::NativeWindowType, None) } {
            Ok(s) => s,
            Err(e) => {
                unsafe { wl_egl_window_destroy(wl_egl) };
                let _ = egl.destroy_context(display, context);
                let _ = egl.terminate(display);
                return Err(e.into());
            }
        };
        if let Err(e) = egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context)) {
            let _ = egl.destroy_surface(display, egl_surface);
            unsafe { wl_egl_window_destroy(wl_egl) };
            let _ = egl.destroy_context(display, context);
            let _ = egl.terminate(display);
            return Err(e.into());
        }
        egl.swap_interval(display, 1)?;
        let target = Target::Layer(Box::new(LayerTarget { conn, queue, st, surface, layer, wl_egl }));
        Self::with_target(target, egl, display, context, egl_surface, width, height)
    }

    /// Draws on the leased glasses connector at `mode` (w, h, hz) through KMS.
    pub fn new_lease(lease: Lease, mode: (u32, u32, u32)) -> Result<Renderer> {
        let kms = Kms::open(lease.fd.try_clone()?, Some(mode)).context("KMS on the leased connector")?;
        let (width, height) = (kms.timing.hdisplay, kms.timing.vdisplay);
        eprintln!(
            "[render] drawing {width}x{height}@{:.3} on {} (leased {}, KMS, atomic flips)",
            kms.timing.refresh_hz(),
            kms.connector_name,
            lease.offer.name
        );
        let gbm = gbm::Device::new(Card(lease.fd.try_clone()?)).context("GBM on the leased fd")?;
        let format = gbm::Format::Xrgb8888;
        let surface: gbm::Surface<framebuffer::Handle> = gbm
            .create_surface(width, height, format, gbm::BufferObjectFlags::SCANOUT | gbm::BufferObjectFlags::RENDERING)
            .context("GBM scanout surface")?;

        let egl = khronos_egl::Instance::new(khronos_egl::Static);
        use gbm::AsRaw;
        const EGL_PLATFORM_GBM_KHR: khronos_egl::Enum = 0x31D7;
        let display = unsafe { egl.get_platform_display(EGL_PLATFORM_GBM_KHR, gbm.as_raw() as *mut c_void, &[khronos_egl::ATTRIB_NONE]) }
            .context("no EGL display on GBM")?;
        egl.initialize(display).context("eglInitialize (GBM)")?;
        egl.bind_api(khronos_egl::OPENGL_ES_API)?;
        // The config whose native visual is the GBM surface's format.
        let mut configs = Vec::with_capacity(64);
        egl.choose_config(display, &CONFIG_ATTRS, &mut configs)?;
        let config = configs
            .into_iter()
            .find(|c| egl.get_config_attrib(display, *c, khronos_egl::NATIVE_VISUAL_ID).is_ok_and(|v| v as u32 == format as u32))
            .context("no EGL config for XRGB8888 scanout")?;
        let context = egl.create_context(display, config, None, &[khronos_egl::CONTEXT_MAJOR_VERSION, 3, khronos_egl::NONE])?;
        let egl_surface = unsafe { egl.create_platform_window_surface(display, config, surface.as_raw() as *mut c_void, &[khronos_egl::ATTRIB_NONE]) }
            .context("EGL window surface on GBM")?;
        egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))?;
        let target = Target::Lease(Box::new(LeaseTarget {
            kms,
            shown: None,
            queued: None,
            surface,
            _gbm: gbm,
            modeset: false,
            refused: 0,
            last_vblank_ns: None,
            last_conn_check: std::time::Instant::now(),
            disconnected: false,
            lease,
        }));
        Self::with_target(target, egl, display, context, egl_surface, width, height)
    }

    /// GL setup shared by both targets (the context is current on `egl_surface`).
    fn with_target(
        target: Target,
        egl: khronos_egl::Instance<khronos_egl::Static>,
        display: khronos_egl::Display,
        context: khronos_egl::Context,
        egl_surface: khronos_egl::Surface,
        width: u32,
        height: u32,
    ) -> Result<Renderer> {
        let gl = unsafe {
            glow::Context::from_loader_function(|s| egl.get_proc_address(s).map_or(std::ptr::null(), |p| p as *const c_void))
        };

        unsafe {
            let program = gl.create_program().map_err(anyhow::Error::msg)?;
            let mut shaders = Vec::with_capacity(2);
            for (kind, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                let sh = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                gl.shader_source(sh, src);
                gl.compile_shader(sh);
                if !gl.get_shader_compile_status(sh) {
                    let log = gl.get_shader_info_log(sh);
                    gl.delete_shader(sh);
                    for s in shaders {
                        gl.delete_shader(s);
                    }
                    gl.delete_program(program);
                    bail!("shader: {log}");
                }
                gl.attach_shader(program, sh);
                shaders.push(sh);
            }
            gl.link_program(program);
            for sh in shaders {
                gl.detach_shader(program, sh);
                gl.delete_shader(sh);
            }
            if !gl.get_program_link_status(program) {
                let log = gl.get_program_info_log(program);
                gl.delete_program(program);
                bail!("program: {log}");
            }
            let loc = |n: &str| gl.get_uniform_location(program, n).with_context(|| format!("uniform {n}"));
            let u = Uniforms { mvp: loc("mvp")?, mode: loc("mode")?, size: loc("size")?, radius: loc("radius")?, grow: loc("grow")?, line: loc("line")?, tint: loc("tint")? };
            let anisotropic = gl.supported_extensions().contains("GL_EXT_texture_filter_anisotropic");

            // 4x multisampled target, resolved into the window's buffer.
            let msaa_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            let msaa_rb = gl.create_renderbuffer().map_err(anyhow::Error::msg)?;
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(msaa_rb));
            gl.renderbuffer_storage_multisample(glow::RENDERBUFFER, SAMPLES, glow::RGBA8, width as i32, height as i32);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(msaa_fbo));
            gl.framebuffer_renderbuffer(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::RENDERBUFFER, Some(msaa_rb));
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                bail!("multisampled framebuffer incomplete");
            }
            let scratch_vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
            gl.bind_vertex_array(Some(scratch_vao));
            let scratch_vbo = gl.create_buffer().map_err(anyhow::Error::msg)?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(scratch_vbo));
            vertex_layout(&gl);
            gl.bind_vertex_array(None);

            // A single-sample copy of the same format to resolve into (a resolve blit can't change format,
            // and the window's buffer has no alpha), then copied to the window.
            let resolve_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(resolve_tex));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, width as i32, height as i32);
            let resolve_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(resolve_fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(resolve_tex), 0);
            // The record: a width x 1 texture blitted with GL_NEAREST across the top RECORD_ROWS rows.
            let record_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(record_tex));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, width as i32, 1);
            let record_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(record_fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(record_tex), 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
            // Constant GL state for the single-program pipeline.
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.use_program(Some(program));
            gl.active_texture(glow::TEXTURE0);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);

            let image_target = egl
                .get_proc_address("glEGLImageTargetTexture2DOES")
                .map(|p| std::mem::transmute::<extern "system" fn(), ImageTargetFn>(p));
            Ok(Renderer {
                target,
                egl,
                display,
                egl_surface,
                context,
                gl,
                program,
                u,
                msaa_fbo,
                msaa_rb,
                resolve_fbo,
                resolve_tex,
                record_fbo,
                record_tex,
                width,
                height,
                items: HashMap::new(),
                sprites: HashMap::new(),
                image_target,
                anisotropic,
                scratch_vao,
                scratch_vbo,
                scratch_buf: Vec::with_capacity(96 * 6 * 5),
                frame: 0,
                capture: None,
            })
        }
    }

    /// If the display target went away (overlay closed, lease revoked, or leased connector
    /// physically unplugged), returns why.
    pub fn close_reason(&mut self) -> Option<&'static str> {
        match &mut self.target {
            Target::Layer(l) => {
                if let Some(guard) = l.queue.prepare_read() {
                    let mut pfd = libc::pollfd { fd: l.conn.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    if unsafe { libc::poll(&mut pfd, 1, 0) } > 0 {
                        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                            l.st.closed = true;
                        } else if pfd.revents & libc::POLLIN != 0 {
                            let _ = guard.read();
                        }
                    }
                }
                let _ = l.queue.dispatch_pending(&mut l.st);
                l.st.closed.then_some("the overlay on the glasses was closed")
            }
            Target::Lease(l) => {
                if l.lease.revoked.load(std::sync::atomic::Ordering::Acquire) {
                    l.disconnected = true;
                    return Some("Hyprland ended the lease on the glasses");
                }
                if l.disconnected {
                    return Some("the glasses' display disconnected");
                }
                // A leased CRTC on amdgpu/i915 keeps completing page flips even after DP unplug,
                // and Hyprland may not revoke the lease; check cached kernel connector state 4x/s.
                if l.last_conn_check.elapsed() >= std::time::Duration::from_millis(250) {
                    l.last_conn_check = std::time::Instant::now();
                    if !l.kms.connector_connected() {
                        l.disconnected = true;
                        return Some("the glasses' display disconnected");
                    }
                }
                None
            }
        }
    }

    /// The overlay was closed, the lease ended, or the leased display disconnected.
    pub fn closed(&mut self) -> bool {
        self.close_reason().is_some()
    }

    /// Waits until the frame drawn last is on screen (lease: its flip event; layer: nothing, the swap
    /// already waited). Call it before taking the pose for the next frame.
    pub fn wait_frame(&mut self) -> Result<()> {
        match &mut self.target {
            Target::Layer(_) => Ok(()),
            Target::Lease(l) => l.wait_flip(),
        }
    }

    /// The last vblank a frame went on screen at (lease only; CLOCK_MONOTONIC ns).
    #[allow(dead_code)]
    pub fn last_vblank_ns(&self) -> Option<u64> {
        match &self.target {
            Target::Layer(_) => None,
            Target::Lease(l) => l.last_vblank_ns,
        }
    }

    /// Puts the drawn frame on screen.
    fn present(&mut self) -> Result<()> {
        match &mut self.target {
            Target::Layer(l) => {
                self.egl.swap_buffers(self.display, self.egl_surface).context("eglSwapBuffers")?;
                let _ = l.conn.flush();
                Ok(())
            }
            Target::Lease(l) => {
                // A flip still queued (wait_frame not called): it has to land before the next.
                l.wait_flip()?;
                self.egl.swap_buffers(self.display, self.egl_surface).context("eglSwapBuffers (GBM)")?;
                // SAFETY: exactly once after each eglSwapBuffers.
                let mut bo = unsafe { l.surface.lock_front_buffer() }.map_err(|e| anyhow::anyhow!("GBM: {e}"))?;
                let fb = match bo.userdata() {
                    Some(fb) => *fb,
                    None => {
                        let modifier = bo.modifier();
                        let fb = if modifier != gbm::Modifier::Invalid {
                            l.kms
                                .card
                                .add_planar_framebuffer(&bo, FbCmd2Flags::MODIFIERS)
                                .or_else(|_| l.kms.card.add_framebuffer(&bo, 24, 32))
                                .context("framebuffer for a GBM buffer")?
                        } else {
                            l.kms.card.add_framebuffer(&bo, 24, 32).context("framebuffer for a GBM buffer")?
                        };
                        bo.set_userdata(fb);
                        fb
                    }
                };
                if l.modeset {
                    if let Err(e) = l.kms.flip(fb, None, self.frame) {
                        // A hot-unplug refuses the flip with EINVAL: don't modeset a disconnected output back on.
                        if !l.kms.connector_connected() {
                            l.disconnected = true;
                            bail!("the glasses' display ({}) disconnected", l.kms.connector_name);
                        }
                        // Refused (the kernel wants a full commit for this buffer): the mode set again with it.
                        if e.raw_os_error() != Some(libc::EINVAL) {
                            return Err(anyhow::Error::new(e).context("page flip"));
                        }
                        l.refused += 1;
                        if l.refused <= 3 || l.refused % 100 == 0 {
                            eprintln!("[render] page flip refused ({} so far): a full commit instead", l.refused);
                        }
                        l.kms.modeset(fb).with_context(|| format!("modeset {} after a refused flip", l.kms.connector_name))?;
                    }
                } else {
                    l.kms.modeset(fb).with_context(|| format!("modeset {}", l.kms.connector_name))?;
                    l.modeset = true;
                }
                l.queued = Some(bo);
                Ok(())
            }
        }
    }

    /// The item's GPU side, made the first time it's seen; its patch rebuilt when it moved.
    unsafe fn gpu_item(&mut self, it: &Item) -> Result<()> {
        let gl = &self.gl;
        let angles = (it.yaw, it.pitch, it.curved);
        if !self.items.contains_key(&it.name) {
            let vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
            gl.bind_vertex_array(Some(vao));
            let vbo = gl.create_buffer().map_err(anyhow::Error::msg)?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            vertex_layout(gl);
            gl.bind_vertex_array(None);
            let tex = mip_texture(gl, self.anisotropic)?;
            let mip_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            self.items.insert(
                it.name.clone(),
                GpuItem {
                    vbo,
                    vao,
                    count: 0,
                    angles: ((f64::NAN, 0.0), (0.0, 0.0), false),
                    tex,
                    size: (0, 0),
                    pool_gen: 0,
                    has_picture: false,
                    rgba: false,
                    mip_fbo,
                    imports: HashMap::new(),
                    seen: 0,
                    taken: (0, None),
                },
            );
        }
        let g = self.items.get_mut(&it.name).unwrap();
        g.seen = self.frame;
        if g.angles != angles {
            g.angles = angles;
            mesh_into(it.yaw, it.pitch, it.curved, &mut self.scratch_buf);
            g.count = (self.scratch_buf.len() / 5) as i32;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(g.vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck(&self.scratch_buf), glow::DYNAMIC_DRAW);
        }
        Ok(())
    }

    /// New pictures from an item's capture: a dmabuf is copied on the GPU (zero copy); shared memory
    /// is uploaded directly from the rotating mmap without holding the capture lock.
    unsafe fn take_picture(&mut self, it: &Item) {
        let (gl, egl, display, target) = (&self.gl, &self.egl, self.display, self.image_target);
        let Some(g) = self.items.get_mut(&it.name) else { return };
        let mut sh = it.source.lock().unwrap();
        // Each item takes each frame once (several can show parts of one source).
        if sh.frames == 0 || sh.width == 0 || sh.height == 0 || g.taken == (sh.frames, it.crop) {
            return;
        }
        g.taken = (sh.frames, it.crop);
        // The part shown, kept inside the source.
        let (cx, cy, cw, ch) = match it.crop {
            Some((x, y, w, h)) => {
                let (x, y) = (x.min(sh.width.saturating_sub(1)), y.min(sh.height.saturating_sub(1)));
                (x, y, w.min(sh.width - x).max(1), h.min(sh.height - y).max(1))
            }
            None => (0, 0, sh.width, sh.height),
        };
        let size = (cw, ch);
        let pool_changed = g.pool_gen != sh.pool_gen;
        if g.size != size || pool_changed {
            g.pool_gen = sh.pool_gen;
            for (_, (img, t, f)) in g.imports.drain() {
                gl.delete_framebuffer(f);
                gl.delete_texture(t);
                let _ = egl.destroy_image(display, img);
            }
        }
        if g.size != size {
            g.size = size;
            gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
            gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, size.0 as i32, size.1 as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(None));
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(g.mip_fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(g.tex), 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        if let Some(d) = sh.dmabuf.clone() {
            if let Entry::Vacant(entry) = g.imports.entry(d.id) {
                let got = match target {
                    Some(t) => import(egl, display, gl, t, &d),
                    None => Err(anyhow::anyhow!("no glEGLImageTargetTexture2DOES")),
                };
                match got {
                    Ok(i) => {
                        entry.insert(i);
                    }
                    Err(e) => {
                        eprintln!("[render] {}: zero copy unavailable ({e:#}); using shared memory", it.name);
                        sh.dmabuf_broken = true;
                        return;
                    }
                }
            }
            drop(sh);
            let (_, _, fbo) = g.imports[&d.id];
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(g.mip_fbo));
            gl.blit_framebuffer(cx as i32, cy as i32, (cx + cw) as i32, (cy + ch) as i32, 0, 0, size.0 as i32, size.1 as i32, glow::COLOR_BUFFER_BIT, glow::NEAREST);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            g.rgba = true; // sampled through EGL: channels already in order
            gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
        } else if let Some(shm) = sh.shm.clone() {
            drop(sh);
            let expected = (shm.width as usize).saturating_mul(shm.height as usize).saturating_mul(4);
            if shm.map.len() < expected || cx + cw > shm.width || cy + ch > shm.height {
                return;
            }
            g.rgba = shm.rgba;
            gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
            if it.crop.is_some() {
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, shm.width as i32);
                gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, cx as i32);
                gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, cy as i32);
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, size.0 as i32, size.1 as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&shm.map)));
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
                gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);
            } else {
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, size.0 as i32, size.1 as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&shm.map)));
            }
        } else {
            return;
        }
        gl.generate_mipmap(glow::TEXTURE_2D);
        g.has_picture = true;
    }

    unsafe fn drop_item(&mut self, name: &str) {
        let gl = &self.gl;
        if let Some(g) = self.items.remove(name) {
            for (_, (img, t, f)) in g.imports {
                gl.delete_framebuffer(f);
                gl.delete_texture(t);
                let _ = self.egl.destroy_image(self.display, img);
            }
            gl.delete_framebuffer(g.mip_fbo);
            gl.delete_texture(g.tex);
            gl.delete_buffer(g.vbo);
            gl.delete_vertex_array(g.vao);
        }
    }

    /// Fills the reusable scratch buffer with these angles and uploads into `scratch_vbo` (already bound).
    unsafe fn upload_scratch(&mut self, yaw: (f64, f64), pitch: (f64, f64), curved: bool) -> i32 {
        mesh_into(yaw, pitch, curved, &mut self.scratch_buf);
        self.gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck(&self.scratch_buf), glow::STREAM_DRAW);
        (self.scratch_buf.len() / 5) as i32
    }

    /// Draws the scene from `head` with the picture spanning `tan` into the multisampled target's
    /// bottom-left `w` x `h` (the items' and sprites' GPU sides already made by `draw`).
    unsafe fn paint(&mut self, scene: &Scene, head: DQuat, tan: (f64, f64), w: i32, h: i32) {
        let proj = DMat4::perspective_rh_gl(2.0 * tan.1.atan(), tan.0 / tan.1, 0.05, 100.0);
        let view = DMat4::from_quat(head.inverse());
        let mvp = (proj * view).as_mat4();

        self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.msaa_fbo));
        self.gl.viewport(0, 0, w, h);
        self.gl.clear(glow::COLOR_BUFFER_BIT);
        self.gl.uniform_matrix_4_f32_slice(Some(&self.u.mvp), false, &mvp.to_cols_array());
        self.gl.enable(glow::BLEND);
        for it in &scene.items {
            let g = &self.items[&it.name];
            let mode = if it.blank { 5 } else if !g.has_picture { 0 } else if g.rgba { 1 } else { 2 };
            self.gl.uniform_1_i32(Some(&self.u.mode), mode);
            self.gl.uniform_2_f32(Some(&self.u.size), (it.yaw.1 - it.yaw.0) as f32, (it.pitch.1 - it.pitch.0) as f32);
            self.gl.uniform_1_f32(Some(&self.u.radius), it.radius as f32);
            self.gl.uniform_4_f32(Some(&self.u.tint), 1.0, 1.0, 1.0, it.alpha);
            if mode == 1 || mode == 2 {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
            }
            self.gl.bind_vertex_array(Some(g.vao));
            self.gl.draw_arrays(glow::TRIANGLES, 0, g.count);
        }
        if !scene.chrome.is_empty() || !scene.sprites.is_empty() {
            self.gl.bind_vertex_array(Some(self.scratch_vao));
            self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.scratch_vbo));
        }
        if !scene.chrome.is_empty() {
            self.gl.uniform_1_i32(Some(&self.u.mode), 3);
            for c in &scene.chrome {
                let grow = c.corner_width.max(c.width) + 0.3;
                let n = self.upload_scratch((c.yaw.0 - grow, c.yaw.1 + grow), (c.pitch.0 - grow, c.pitch.1 + grow), c.curved);
                self.gl.uniform_2_f32(Some(&self.u.size), (c.yaw.1 - c.yaw.0) as f32, (c.pitch.1 - c.pitch.0) as f32);
                self.gl.uniform_1_f32(Some(&self.u.radius), c.radius as f32);
                self.gl.uniform_1_f32(Some(&self.u.grow), grow as f32);
                self.gl.uniform_3_f32(Some(&self.u.line), c.width as f32, c.corner_width as f32, c.corner_len as f32);
                self.gl.uniform_4_f32(Some(&self.u.tint), c.color[0], c.color[1], c.color[2], c.color[3]);
                self.gl.draw_arrays(glow::TRIANGLES, 0, n);
            }
        }
        if !scene.sprites.is_empty() {
            self.gl.uniform_1_i32(Some(&self.u.mode), 4);
            for sp in &scene.sprites {
                let n = self.upload_scratch(sp.yaw, sp.pitch, false);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.sprites[&sp.key].tex));
                self.gl.draw_arrays(glow::TRIANGLES, 0, n);
            }
        }
        self.gl.disable(glow::BLEND);
    }

    /// Draws one frame from `head` (head -> world) with the picture spanning `tan` (half-angle tangents),
    /// stamps the record (`record` is the RGBA row, `width` wide), and presents it (waits for vsync).
    /// Returns the top row read back when `read_back` (to check the record decodes).
    pub fn draw(&mut self, scene: &Scene, head: DQuat, tan: (f64, f64), record: Option<&[u8]>, read_back: bool) -> Result<Option<Vec<u8>>> {
        let (w, h) = (self.width as i32, self.height as i32);
        unsafe {
            for it in &scene.items {
                self.gpu_item(it)?;
                if !it.blank {
                    self.take_picture(it);
                }
            }
            // Items gone from the scene: their GPU side goes too.
            let gone: Vec<String> = self.items.iter().filter(|(_, g)| g.seen != self.frame).map(|(n, _)| n.clone()).collect();
            for n in gone {
                self.drop_item(&n);
            }
            // Sprites: a texture per key, uploaded once.
            for sp in &scene.sprites {
                if let Some(g) = self.sprites.get_mut(&sp.key) {
                    g.seen = self.frame;
                    continue;
                }
                let tex = mip_texture(&self.gl, self.anisotropic)?;
                self.gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, sp.w as i32, sp.h as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&sp.rgba)));
                self.gl.generate_mipmap(glow::TEXTURE_2D);
                self.sprites.insert(sp.key.clone(), GpuSprite { tex, seen: self.frame });
            }
            let stale: Vec<String> = self.sprites.iter().filter(|(_, g)| self.frame.saturating_sub(g.seen) > 120).map(|(k, _)| k.clone()).collect();
            for k in stale {
                if let Some(g) = self.sprites.remove(&k) {
                    self.gl.delete_texture(g.tex);
                }
            }

            self.paint(scene, head, tan, w, h);
            let gl = &self.gl;
            // Resolve into the window's buffer.
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.msaa_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.resolve_fbo));
            gl.blit_framebuffer(0, 0, w, h, 0, 0, w, h, glow::COLOR_BUFFER_BIT, glow::NEAREST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.resolve_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            gl.blit_framebuffer(0, 0, w, h, 0, 0, w, h, glow::COLOR_BUFFER_BIT, glow::NEAREST);
            // GL errors are sticky: check periodically instead of forcing a glthread sync every frame.
            if self.frame % 600 == 0 {
                let err = gl.get_error();
                if err != glow::NO_ERROR {
                    eprintln!("[render] GL error 0x{err:04X}");
                }
            }

            // The record over the top two rows (GL's y runs up: rows h-2 and h-1).
            // Upload 1 row and stretch with GL_NEAREST across RECORD_ROWS: zero per-frame copy/alloc.
            let mut readback = None;
            if let Some(row) = record {
                let rows = hostrender::RECORD_ROWS as i32;
                gl.bind_texture(glow::TEXTURE_2D, Some(self.record_tex));
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w, 1, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(row)));
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.record_fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                gl.blit_framebuffer(0, 0, w, 1, 0, h - rows, w, h, glow::COLOR_BUFFER_BIT, glow::NEAREST);
                if read_back {
                    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                    let mut px = vec![0u8; (w * 4) as usize];
                    gl.read_pixels(0, h - 1, w, 1, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut px)));
                    readback = Some(px);
                }
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.present()?;
            self.frame += 1;
            Ok(readback)
        }
    }

    /// For a recording, after `draw`: when `due` (the frame's time), puts a frame into the next pixel
    /// buffer: the glasses' frame as drawn (`view` None), or the scene drawn again from `view`'s pose and
    /// tangents; `size` the video's. Then hands every finished frame (its time, `Some(RGBX)` or `None`
    /// if `can_accept()` was false so GPU readback was skipped) to `take`.
    pub fn capture(
        &mut self,
        scene: &Scene,
        view: Option<(DQuat, (f64, f64))>,
        size: (u32, u32),
        due: Option<u64>,
        can_accept: impl Fn() -> bool,
        mut take: impl FnMut(u64, Option<&[u8]>),
    ) -> Result<()> {
        unsafe {
            if self.capture.as_ref().is_some_and(|c| c.size != size) {
                self.capture_stop();
            }
            if self.capture.is_none() {
                self.capture = Some(self.capture_new(size)?);
            }
            let bytes = (size.0 * size.1 * 4) as usize;
            // Finished reads, oldest first (`c.next` is the oldest slot when the ring is full).
            {
                let gl = &self.gl;
                let c = self.capture.as_mut().unwrap();
                for k in 0..CAPTURE_SLOTS {
                    let slot = &mut c.slots[(c.next + k) % CAPTURE_SLOTS];
                    let Some((fence, t)) = slot.pending else { continue };
                    let st = gl.client_wait_sync(fence, 0, 0);
                    if st != glow::ALREADY_SIGNALED && st != glow::CONDITION_SATISFIED {
                        continue;
                    }
                    gl.delete_sync(fence);
                    slot.pending = None;
                    if !can_accept() {
                        take(t, None);
                        continue;
                    }
                    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(slot.pbo));
                    let p = gl.map_buffer_range(glow::PIXEL_PACK_BUFFER, 0, bytes as i32, glow::MAP_READ_BIT);
                    if !p.is_null() {
                        take(t, Some(std::slice::from_raw_parts(p, bytes)));
                        gl.unmap_buffer(glow::PIXEL_PACK_BUFFER);
                    }
                    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
                }
            }
            let Some(t) = due else { return Ok(()) };
            let (fbo, slot_i) = {
                let c = self.capture.as_ref().unwrap();
                if c.slots[c.next].pending.is_some() {
                    return Ok(()); // the GPU is behind: no frame this time
                }
                (c.fbo, c.next)
            };
            let (cw, ch) = (size.0 as i32, size.1 as i32);
            // The picture into the resolve target's bottom-left (src_w x src_h), GL's way up.
            let (sw, sh) = match view {
                None => (self.width as i32, self.height as i32), // still there from `draw`
                Some((head, tan)) => {
                    // Scale down uniformly if the target framebuffer is smaller than `size`, preserving aspect ratio.
                    let scale = ((self.width as f64 / cw as f64).min(self.height as f64 / ch as f64)).min(1.0);
                    let sw = ((cw as f64 * scale).round() as i32).clamp(1, self.width as i32);
                    let sh = ((ch as f64 * scale).round() as i32).clamp(1, self.height as i32);
                    self.paint(scene, head, tan, sw, sh);
                    self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.msaa_fbo));
                    self.gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.resolve_fbo));
                    self.gl.blit_framebuffer(0, 0, sw, sh, 0, 0, sw, sh, glow::COLOR_BUFFER_BIT, glow::NEAREST);
                    (sw, sh)
                }
            };
            let gl = &self.gl;
            // Flipped (rows from the top, as video wants) and scaled into the capture target.
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.resolve_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(fbo));
            let filter = if (sw, sh) == (cw, ch) { glow::NEAREST } else { glow::LINEAR };
            gl.blit_framebuffer(0, 0, sw, sh, 0, ch, cw, 0, glow::COLOR_BUFFER_BIT, filter);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            let c = self.capture.as_mut().unwrap();
            let slot = &mut c.slots[slot_i];
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(slot.pbo));
            gl.read_pixels(0, 0, cw, ch, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::BufferOffset(0));
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            let fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).map_err(anyhow::Error::msg)?;
            gl.flush();
            slot.pending = Some((fence, t));
            c.next = (c.next + 1) % CAPTURE_SLOTS;
            Ok(())
        }
    }

    unsafe fn capture_new(&self, size: (u32, u32)) -> Result<Capture> {
        let gl = &self.gl;
        let tex = gl.create_texture().map_err(anyhow::Error::msg)?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, size.0 as i32, size.1 as i32);
        let fbo = match gl.create_framebuffer() {
            Ok(f) => f,
            Err(e) => {
                gl.delete_texture(tex);
                bail!("{e}");
            }
        };
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0);
        let complete = gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if !complete {
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
            bail!("capture framebuffer incomplete");
        }
        let mut slots: Vec<CaptureSlot> = Vec::with_capacity(CAPTURE_SLOTS);
        for _ in 0..CAPTURE_SLOTS {
            let pbo = match gl.create_buffer() {
                Ok(b) => b,
                Err(e) => {
                    for s in slots {
                        gl.delete_buffer(s.pbo);
                    }
                    gl.delete_framebuffer(fbo);
                    gl.delete_texture(tex);
                    bail!("{e}");
                }
            };
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(pbo));
            gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, (size.0 * size.1 * 4) as i32, glow::STREAM_READ);
            slots.push(CaptureSlot { pbo, pending: None });
        }
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
        Ok(Capture { size, fbo, tex, slots, next: 0 })
    }

    /// Lets go of the recording's GPU side (frames still in flight are dropped).
    pub fn capture_stop(&mut self) {
        let Some(c) = self.capture.take() else { return };
        unsafe {
            for s in c.slots {
                if let Some((f, _)) = s.pending {
                    self.gl.delete_sync(f);
                }
                self.gl.delete_buffer(s.pbo);
            }
            self.gl.delete_framebuffer(c.fbo);
            self.gl.delete_texture(c.tex);
        }
    }
}

impl LeaseTarget {
    /// Waits for the queued flip's event: then it is on screen and the buffer before it is free.
    fn wait_flip(&mut self) -> Result<()> {
        if self.queued.is_none() {
            return Ok(());
        }
        let end = std::time::Instant::now() + FLIP_TIMEOUT;
        loop {
            let (mut done, mut at) = (false, None);
            let left = end.saturating_duration_since(std::time::Instant::now()).as_millis().clamp(1, 100) as i32;
            self.kms
                .read_events(left, |e| {
                    done = true;
                    // The first flip after the modeset has timestamp 0: done, but no vblank time.
                    if e.has_time() {
                        at = Some(e.vblank_ns);
                    }
                })
                .context("reading DRM events")?;
            if done {
                self.shown = self.queued.take(); // the one before goes back to GBM
                if at.is_some() {
                    self.last_vblank_ns = at;
                }
                return Ok(());
            }
            if self.lease.revoked.load(std::sync::atomic::Ordering::Acquire) {
                self.disconnected = true;
                bail!("the compositor ended the lease on {}", self.lease.offer.name);
            }
            if !self.kms.connector_connected() {
                self.disconnected = true;
                bail!("the glasses' display ({}) disconnected", self.kms.connector_name);
            }
            if std::time::Instant::now() > end {
                bail!("no page flip on {} completed within {} ms", self.kms.connector_name, FLIP_TIMEOUT.as_millis());
            }
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // Clean up GL objects and EGLImages while the context is still current.
        self.capture_stop();
        unsafe {
            for (_, g) in self.items.drain() {
                for (_, (img, t, f)) in g.imports {
                    self.gl.delete_framebuffer(f);
                    self.gl.delete_texture(t);
                    let _ = self.egl.destroy_image(self.display, img);
                }
                self.gl.delete_framebuffer(g.mip_fbo);
                self.gl.delete_texture(g.tex);
                self.gl.delete_buffer(g.vbo);
                self.gl.delete_vertex_array(g.vao);
            }
            for (_, s) in self.sprites.drain() {
                self.gl.delete_texture(s.tex);
            }
            self.gl.delete_framebuffer(self.msaa_fbo);
            self.gl.delete_renderbuffer(self.msaa_rb);
            self.gl.delete_framebuffer(self.resolve_fbo);
            self.gl.delete_texture(self.resolve_tex);
            self.gl.delete_framebuffer(self.record_fbo);
            self.gl.delete_texture(self.record_tex);
            self.gl.delete_buffer(self.scratch_vbo);
            self.gl.delete_vertex_array(self.scratch_vao);
            self.gl.delete_program(self.program);
        }
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, self.egl_surface);
        let _ = self.egl.destroy_context(self.display, self.context);
        match &mut self.target {
            Target::Layer(l) => {
                unsafe { wl_egl_window_destroy(l.wl_egl) };
                let _ = self.egl.terminate(self.display);
                l.layer.destroy();
                l.surface.destroy();
                let _ = l.conn.flush();
            }
            Target::Lease(l) => {
                let gone = l.disconnected || l.lease.revoked.load(std::sync::atomic::Ordering::Acquire);
                // Let the last flip land, then turn the output off: dark glasses, not a frozen frame.
                if !gone {
                    let _ = l.wait_flip();
                }
                if l.modeset {
                    if let Err(e) = l.kms.disable() {
                        if !gone {
                            eprintln!("[render] turning {} off: {e}", l.kms.connector_name);
                        }
                    }
                }
                l.shown = None;
                l.queued = None;
                // EGL lets go of the GBM device before it is destroyed (with the target, after this).
                let _ = self.egl.terminate(self.display);
            }
        }
    }
}

fn bytemuck(v: &[f32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
    fn event(st: &mut Self, reg: &wl_registry::WlRegistry, ev: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "zwlr_layer_shell_v1" => st.layer_shell = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_output" if version >= 4 => {
                    let o = reg.bind(name, 4, qh, ());
                    st.outputs.push((o, String::new()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WlState {
    fn event(st: &mut Self, o: &wl_output::WlOutput, ev: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = ev {
            if let Some(e) = st.outputs.iter_mut().find(|(x, _)| x == o) {
                e.1 = name;
            }
        }
    }
}

impl Dispatch<layer_surface::ZwlrLayerSurfaceV1, ()> for WlState {
    fn event(st: &mut Self, l: &layer_surface::ZwlrLayerSurfaceV1, ev: layer_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            layer_surface::Event::Configure { serial, width, height } => {
                l.ack_configure(serial);
                if st.configured.is_none() {
                    st.configured = Some((width, height));
                } else if st.configured != Some((width, height)) {
                    eprintln!("[render] the glasses' monitor changed size to {width}x{height}; restart to follow");
                }
            }
            layer_surface::Event::Closed => st.closed = true,
            _ => {}
        }
    }
}

macro_rules! ignore_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for WlState {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore_events!(wl_compositor::WlCompositor, wl_surface::WlSurface, wl_region::WlRegion, layer_shell::ZwlrLayerShellV1);
