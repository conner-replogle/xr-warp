//! Draws the monitors into a full-screen overlay surface on the glasses' monitor (wlr-layer-shell,
//! EGL + OpenGL ES 3), from the head pose, and stamps each frame's top two rows with that pose
//! (host render: the glasses late-warp it to the newest pose and correct for the lenses themselves).
//! What the Mac app's `SpaceView` does, minus everything but the screens.

use crate::capture::{Dmabuf, Shared};
use crate::menu::Panel;
use std::collections::HashMap;
use crate::hostrender;
use anyhow::{bail, Context, Result};
use glam::{DMat4, DQuat, DVec3};
use glow::HasContext;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use wayland_client::protocol::{wl_compositor, wl_output, wl_region, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as layer_shell, zwlr_layer_surface_v1 as layer_surface};

#[link(name = "wayland-egl")]
extern "C" {
    fn wl_egl_window_create(surface: *mut c_void, width: i32, height: i32) -> *mut c_void;
    fn wl_egl_window_destroy(window: *mut c_void);
}

/// One monitor in the space: the angles it spans (degrees; yaw right +, pitch up +) and its pictures.
pub struct Screen {
    pub name: String,
    pub yaw: (f64, f64),
    pub pitch: (f64, f64),
    pub source: Arc<Mutex<Shared>>,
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
uniform int mode; // 0 placeholder, 1 R G B A in memory, 2 B G R A in memory
out vec4 color;
void main() {
    if (mode == 0) {
        // No picture yet: a dark panel with a grid, so placement and tracking are visible.
        vec2 g = abs(fract(v_uv * vec2(16.0, 9.0)) - 0.5);
        float line = step(0.47, max(g.x, g.y));
        color = mix(vec4(0.08, 0.09, 0.12, 1.0), vec4(0.3, 0.35, 0.45, 1.0), line);
        return;
    }
    vec4 c = texture(tex, v_uv);
    color = vec4(mode == 2 ? c.bgr : c.rgb, 1.0);
}
"#;

struct GpuScreen {
    vao: glow::VertexArray,
    count: i32,
    tex: glow::Texture,
    size: (u32, u32),
    has_picture: bool,
    rgba: bool,
    upload: Vec<u8>,
    /// Framebuffer over `tex` level 0 (the GPU copy's target).
    mip_fbo: glow::Framebuffer,
    /// Each capture dmabuf imported once: id -> (image, texture over it, framebuffer over that).
    imports: HashMap<u64, (khronos_egl::Image, glow::Texture, glow::Framebuffer)>,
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
    use std::os::fd::AsRawFd;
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
    let tex = gl.create_texture().map_err(anyhow::Error::msg)?;
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    target(glow::TEXTURE_2D, image.as_ptr());
    let fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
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

pub struct Renderer {
    conn: Connection,
    queue: EventQueue<WlState>,
    st: WlState,
    _surface: wl_surface::WlSurface,
    _layer: layer_surface::ZwlrLayerSurfaceV1,
    egl: khronos_egl::Instance<khronos_egl::Static>,
    display: khronos_egl::Display,
    egl_surface: khronos_egl::Surface,
    context: khronos_egl::Context,
    wl_egl: *mut c_void,
    gl: glow::Context,
    program: glow::Program,
    u_mvp: glow::UniformLocation,
    u_mode: glow::UniformLocation,
    msaa_fbo: glow::Framebuffer,
    resolve_fbo: glow::Framebuffer,
    record_fbo: glow::Framebuffer,
    record_tex: glow::Texture,
    pub width: u32,
    pub height: u32,
    screens: Vec<GpuScreen>,
    image_target: Option<ImageTargetFn>,
    /// The menu: vertex array + buffer, mipmapped texture, and the panel version they hold.
    panel_vao: glow::VertexArray,
    panel_vbo: glow::Buffer,
    panel_tex: glow::Texture,
    panel_count: i32,
    panel_version: Option<u64>,
    pub frame: u64,
}

const DISTANCE: f64 = 1.5; // metres; the stable plane is at infinity, so only the angles matter
const SAMPLES: i32 = 4;

fn direction(yaw_deg: f64, pitch_deg: f64) -> DVec3 {
    let (y, p) = (yaw_deg.to_radians(), pitch_deg.to_radians());
    DVec3::new(y.sin() * p.cos(), p.sin(), -y.cos() * p.cos())
}

/// A patch of the sphere around the viewer spanning the screen's angles: triangles of (x y z u v).
fn mesh(yaw_range: (f64, f64), pitch_range: (f64, f64)) -> Vec<f32> {
    const NX: usize = 48;
    const NY: usize = 27;
    let vert = |i: usize, j: usize| -> [f32; 5] {
        let (u, v) = (i as f64 / NX as f64, j as f64 / NY as f64);
        let yaw = yaw_range.0 + (yaw_range.1 - yaw_range.0) * u;
        let pitch = pitch_range.1 - (pitch_range.1 - pitch_range.0) * v;
        let p = direction(yaw, pitch) * DISTANCE;
        [p.x as f32, p.y as f32, p.z as f32, u as f32, v as f32]
    };
    let mut out = Vec::with_capacity(NX * NY * 6 * 5);
    for j in 0..NY {
        for i in 0..NX {
            for (a, b) in [(i, j), (i + 1, j), (i + 1, j + 1), (i, j), (i + 1, j + 1), (i, j + 1)] {
                out.extend_from_slice(&vert(a, b));
            }
        }
    }
    out
}

impl Renderer {
    pub fn new(output_name: &str, screens: &[Screen]) -> Result<Renderer> {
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
        let attrs = [
            khronos_egl::RED_SIZE, 8, khronos_egl::GREEN_SIZE, 8, khronos_egl::BLUE_SIZE, 8, khronos_egl::ALPHA_SIZE, 0,
            khronos_egl::SURFACE_TYPE, khronos_egl::WINDOW_BIT, khronos_egl::RENDERABLE_TYPE, khronos_egl::OPENGL_ES3_BIT, khronos_egl::NONE,
        ];
        let config = egl.choose_first_config(display, &attrs)?.context("no 8-bit RGB EGL config")?;
        let context = egl.create_context(display, config, None, &[khronos_egl::CONTEXT_MAJOR_VERSION, 3, khronos_egl::NONE])?;
        let wl_egl = unsafe { wl_egl_window_create(surface.id().as_ptr() as *mut c_void, width as i32, height as i32) };
        if wl_egl.is_null() {
            bail!("wl_egl_window_create failed");
        }
        let egl_surface = unsafe { egl.create_window_surface(display, config, wl_egl as khronos_egl::NativeWindowType, None) }?;
        egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))?;
        egl.swap_interval(display, 1)?;
        let gl = unsafe {
            glow::Context::from_loader_function(|s| egl.get_proc_address(s).map_or(std::ptr::null(), |p| p as *const c_void))
        };

        unsafe {
            let program = gl.create_program().map_err(anyhow::Error::msg)?;
            for (kind, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                let sh = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                gl.shader_source(sh, src);
                gl.compile_shader(sh);
                if !gl.get_shader_compile_status(sh) {
                    bail!("shader: {}", gl.get_shader_info_log(sh));
                }
                gl.attach_shader(program, sh);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                bail!("program: {}", gl.get_program_info_log(program));
            }
            let u_mvp = gl.get_uniform_location(program, "mvp").context("mvp")?;
            let u_mode = gl.get_uniform_location(program, "mode").context("mode")?;
            let anisotropic = gl.supported_extensions().contains("GL_EXT_texture_filter_anisotropic");

            let mut gpu = vec![];
            for s in screens {
                let m = mesh(s.yaw, s.pitch);
                let vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
                gl.bind_vertex_array(Some(vao));
                let vbo = gl.create_buffer().map_err(anyhow::Error::msg)?;
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck(&m), glow::STATIC_DRAW);
                gl.enable_vertex_attrib_array(0);
                gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 20, 0);
                gl.enable_vertex_attrib_array(1);
                gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 20, 12);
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
                let mip_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
                gpu.push(GpuScreen { vao, count: (m.len() / 5) as i32, tex, size: (0, 0), has_picture: false, rgba: false, upload: vec![], mip_fbo, imports: HashMap::new() });
            }

            // 4x multisampled target, resolved into the window's buffer.
            let msaa_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            let rb = gl.create_renderbuffer().map_err(anyhow::Error::msg)?;
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(rb));
            gl.renderbuffer_storage_multisample(glow::RENDERBUFFER, SAMPLES, glow::RGBA8, width as i32, height as i32);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(msaa_fbo));
            gl.framebuffer_renderbuffer(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::RENDERBUFFER, Some(rb));
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                bail!("multisampled framebuffer incomplete");
            }
            // The menu panel's buffers (filled when it opens).
            let panel_vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
            gl.bind_vertex_array(Some(panel_vao));
            let panel_vbo = gl.create_buffer().map_err(anyhow::Error::msg)?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(panel_vbo));
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 20, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 20, 12);
            let panel_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(panel_tex));
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_vertex_array(None);

            // A single-sample copy of the same format to resolve into (a resolve blit can't change format,
            // and the window's buffer has no alpha), then copied to the window.
            let resolve_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(resolve_tex));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, width as i32, height as i32);
            let resolve_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(resolve_fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(resolve_tex), 0);
            // The record: a width x 2 texture blitted over the top two rows.
            let record_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(record_tex));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, width as i32, hostrender::RECORD_ROWS as i32);
            let record_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(record_fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(record_tex), 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);

            let image_target = egl
                .get_proc_address("glEGLImageTargetTexture2DOES")
                .map(|p| std::mem::transmute::<extern "system" fn(), ImageTargetFn>(p));
            Ok(Renderer {
                conn,
                queue,
                st,
                _surface: surface,
                _layer: layer,
                egl,
                display,
                egl_surface,
                context,
                wl_egl,
                gl,
                program,
                u_mvp,
                u_mode,
                msaa_fbo,
                resolve_fbo,
                record_fbo,
                record_tex,
                width,
                height,
                screens: gpu,
                image_target,
                panel_vao,
                panel_vbo,
                panel_tex,
                panel_count: 0,
                panel_version: None,
                frame: 0,
            })
        }
    }

    pub fn closed(&mut self) -> bool {
        let _ = self.queue.dispatch_pending(&mut self.st);
        self.st.closed
    }

    /// Draws one frame from `head` (head -> world) with the picture spanning `tan` (half-angle tangents),
    /// stamps the record (`record` is the RGBA row, `width` wide), and presents it (waits for vsync).
    /// Returns the top row read back when `read_back` (to check the record decodes).
    pub fn draw(&mut self, screens: &[Screen], panel: Option<&Panel>, head: DQuat, tan: (f64, f64), record: Option<&[u8]>, read_back: bool) -> Result<Option<Vec<u8>>> {
        let gl = &self.gl;
        let (w, h) = (self.width as i32, self.height as i32);
        unsafe {
            // New pictures from the captures: a dmabuf is copied on the GPU (zero copy); shared memory is
            // swapped out of the capture thread's hands and uploaded.
            let (egl, display, target) = (&self.egl, self.display, self.image_target);
            for (g, s) in self.screens.iter_mut().zip(screens) {
                let mut sh = s.source.lock().unwrap();
                if !sh.fresh {
                    continue;
                }
                sh.fresh = false;
                let size = (sh.width, sh.height);
                if g.size != size {
                    g.size = size;
                    gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
                    gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, size.0 as i32, size.1 as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(None));
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(g.mip_fbo));
                    gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(g.tex), 0);
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    for (_, (img, t, f)) in g.imports.drain() {
                        gl.delete_framebuffer(f);
                        gl.delete_texture(t);
                        let _ = egl.destroy_image(display, img);
                    }
                }
                if let Some(d) = sh.dmabuf.clone() {
                    if !g.imports.contains_key(&d.id) {
                        let got = match target {
                            Some(t) => import(egl, display, gl, t, &d),
                            None => Err(anyhow::anyhow!("no glEGLImageTargetTexture2DOES")),
                        };
                        match got {
                            Ok(i) => {
                                g.imports.insert(d.id, i);
                            }
                            Err(e) => {
                                eprintln!("[render] {}: zero copy unavailable ({e:#}); using shared memory", s.name);
                                sh.dmabuf_broken = true;
                                continue;
                            }
                        }
                    }
                    drop(sh);
                    let (_, _, fbo) = g.imports[&d.id];
                    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(g.mip_fbo));
                    gl.blit_framebuffer(0, 0, size.0 as i32, size.1 as i32, 0, 0, size.0 as i32, size.1 as i32, glow::COLOR_BUFFER_BIT, glow::NEAREST);
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    g.rgba = true; // sampled through EGL: channels already in order
                } else {
                    std::mem::swap(&mut g.upload, &mut sh.pixels);
                    g.rgba = sh.rgba;
                    drop(sh);
                    gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
                    gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, size.0 as i32, size.1 as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&g.upload)));
                }
                gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
                gl.generate_mipmap(glow::TEXTURE_2D);
                g.has_picture = true;
            }

            let proj = DMat4::perspective_rh_gl(2.0 * tan.1.atan(), tan.0 / tan.1, 0.05, 100.0);
            let view = DMat4::from_quat(head.inverse());
            let mvp = (proj * view).as_mat4();

            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.msaa_fbo));
            gl.viewport(0, 0, w, h);
            gl.clear_color(0.0, 0.0, 0.0, 1.0); // black = nothing on the glasses
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.use_program(Some(self.program));
            gl.uniform_matrix_4_f32_slice(Some(&self.u_mvp), false, &mvp.to_cols_array());
            gl.active_texture(glow::TEXTURE0);
            for g in &self.screens {
                let mode = if !g.has_picture { 0 } else if g.rgba { 1 } else { 2 };
                gl.uniform_1_i32(Some(&self.u_mode), mode);
                gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
                gl.bind_vertex_array(Some(g.vao));
                gl.draw_arrays(glow::TRIANGLES, 0, g.count);
            }
            // The menu, over the screens.
            if let Some(p) = panel {
                if self.panel_version != Some(p.version) {
                    self.panel_version = Some(p.version);
                    let m = mesh(p.yaw, p.pitch);
                    self.panel_count = (m.len() / 5) as i32;
                    gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.panel_vbo));
                    gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck(&m), glow::DYNAMIC_DRAW);
                    gl.bind_texture(glow::TEXTURE_2D, Some(self.panel_tex));
                    gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, p.width as i32, p.height as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&p.rgba)));
                    gl.generate_mipmap(glow::TEXTURE_2D);
                }
                gl.uniform_1_i32(Some(&self.u_mode), 1);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.panel_tex));
                gl.bind_vertex_array(Some(self.panel_vao));
                gl.draw_arrays(glow::TRIANGLES, 0, self.panel_count);
            }
            // Resolve into the window's buffer.
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.msaa_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.resolve_fbo));
            gl.blit_framebuffer(0, 0, w, h, 0, 0, w, h, glow::COLOR_BUFFER_BIT, glow::NEAREST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.resolve_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            gl.blit_framebuffer(0, 0, w, h, 0, 0, w, h, glow::COLOR_BUFFER_BIT, glow::NEAREST);
            let err = gl.get_error();
            if err != glow::NO_ERROR && self.frame % 600 == 0 {
                eprintln!("[render] GL error 0x{err:04X}");
            }

            // The record over the top two rows (GL's y runs up: rows h-2 and h-1).
            let mut readback = None;
            if let Some(row) = record {
                let rows = hostrender::RECORD_ROWS as i32;
                let mut both = Vec::with_capacity(row.len() * 2);
                both.extend_from_slice(row);
                both.extend_from_slice(row);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.record_tex));
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w, rows, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(Some(&both)));
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.record_fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                gl.blit_framebuffer(0, 0, w, rows, 0, h - rows, w, h, glow::COLOR_BUFFER_BIT, glow::NEAREST);
                if read_back {
                    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                    let mut px = vec![0u8; (w * 4) as usize];
                    gl.read_pixels(0, h - 1, w, 1, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut px)));
                    readback = Some(px);
                }
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.egl.swap_buffers(self.display, self.egl_surface).context("eglSwapBuffers")?;
            self.frame += 1;
            let _ = self.conn.flush();
            Ok(readback)
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, self.egl_surface);
        let _ = self.egl.destroy_context(self.display, self.context);
        unsafe { wl_egl_window_destroy(self.wl_egl) };
        self._layer.destroy();
        self._surface.destroy();
        let _ = self.conn.flush();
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
