//! What the real monitors show while you're in the glasses: black, with a small dim glasses glyph,
//! "Glasses in use" and the key that brings you back. A wlr-layer-shell overlay per monitor, drawn once
//! into shared memory. The surfaces belong to this process, so if xr-warp dies they go with it.

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use anyhow::{bail, Context, Result};
use memmap2::MmapMut;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use std::thread::JoinHandle;
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as layer_shell, zwlr_layer_surface_v1 as layer_surface};

pub const ESCAPE_KEYS: &str = "Super + Alt + Esc";

static HANDLE: Mutex<Option<(OwnedFd, JoinHandle<()>)>> = Mutex::new(None);

/// Takes the covers down immediately and waits for the Wayland thread to finish destroying them.
pub fn stop() {
    if let Some((wake, join)) = HANDLE.lock().unwrap().take() {
        let one: u64 = 1;
        unsafe {
            libc::write(wake.as_raw_fd(), (&one as *const u64).cast(), 8);
        }
        let _ = join.join();
    }
}

struct Cover {
    output: String,
    scale: i32,
    surface: wl_surface::WlSurface,
    layer: layer_surface::ZwlrLayerSurfaceV1,
    drawn: bool,
    buffer: Option<wl_buffer::WlBuffer>,
}

#[derive(Default)]
struct St {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<layer_shell::ZwlrLayerShellV1>,
    outputs: Vec<(wl_output::WlOutput, String)>,
    /// (layer surface id, configured size)
    configures: Vec<(u32, u32, u32)>,
}

/// Covers the outputs named (with their scales) until `stop()`.
pub fn start(outputs: Vec<(String, f64)>) -> Result<()> {
    stop();
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue::<St>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut st = St::default();
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?;
    let compositor = st.compositor.clone().context("no wl_compositor")?;
    let shell = st.layer_shell.clone().context("no wlr-layer-shell")?;
    let mut covers = vec![];
    for (name, scale) in outputs {
        let Some(out) = st.outputs.iter().find(|(_, n)| *n == name).map(|(o, _)| o.clone()) else {
            eprintln!("[cover] no Wayland output {name}");
            continue;
        };
        let surface = compositor.create_surface(&qh, ());
        let layer = shell.get_layer_surface(&surface, Some(&out), layer_shell::Layer::Overlay, "xr-warp-cover".into(), &qh, ());
        use layer_surface::Anchor;
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(layer_surface::KeyboardInteractivity::None);
        surface.commit();
        covers.push(Cover { output: name, scale: scale.ceil().max(1.0) as i32, surface, layer, drawn: false, buffer: None });
    }
    let raw_efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw_efd < 0 {
        bail!("eventfd: {}", std::io::Error::last_os_error());
    }
    let wake = unsafe { OwnedFd::from_raw_fd(raw_efd) };
    let thread_wake = wake.try_clone()?;
    let font = crate::menu::system_font("sans");
    let join = std::thread::Builder::new().name("xr.cover".into()).spawn(move || {
        let wl_fd = conn.as_fd().as_raw_fd();
        let w_fd = thread_wake.as_raw_fd();
        loop {
            let _ = queue.dispatch_pending(&mut st);
            for (id, w, h) in std::mem::take(&mut st.configures) {
                if let Some(c) = covers.iter_mut().find(|c| c.layer.id().protocol_id() == id) {
                    if c.drawn || w == 0 || h == 0 {
                        continue;
                    }
                    match draw(&st, &qh, c, w, h, font.as_ref()) {
                        Ok(()) => c.drawn = true,
                        Err(e) => eprintln!("[cover] {}: {e:#}", c.output),
                    }
                }
            }
            let _ = conn.flush();
            if let Some(guard) = queue.prepare_read() {
                let mut pfds = [
                    libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: w_fd, events: libc::POLLIN, revents: 0 },
                ];
                let r = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if r < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if pfds[1].revents != 0 || pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    drop(guard);
                    break;
                }
                if pfds[0].revents & libc::POLLIN != 0 && guard.read().is_err() {
                    break;
                }
            }
        }
        for c in &covers {
            c.layer.destroy();
            c.surface.destroy();
            if let Some(b) = &c.buffer {
                b.destroy();
            }
        }
        let _ = conn.flush();
    })?;
    *HANDLE.lock().unwrap() = Some((wake, join));
    Ok(())
}

fn draw(st: &St, qh: &QueueHandle<St>, c: &mut Cover, w: u32, h: u32, font: Option<&FontVec>) -> Result<()> {
    let s = c.scale;
    let (pw, ph) = (w as usize * s as usize, h as usize * s as usize);
    let size = pw * ph * 4;
    // Paint directly into the zero-filled memfd mmap: untouched black pages are never faulted in.
    let fd = memfd()?;
    let file = std::fs::File::from(fd);
    file.set_len(size as u64)?;
    {
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        paint(&mut map, pw, ph, s as f32, font);
    }
    let shm = st.shm.as_ref().context("no wl_shm")?;
    let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
    let buffer = pool.create_buffer(0, pw as i32, ph as i32, pw as i32 * 4, wl_shm::Format::Xrgb8888, qh, ());
    pool.destroy();
    c.surface.set_buffer_scale(s);
    c.surface.attach(Some(&buffer), 0, 0);
    c.surface.damage_buffer(0, 0, pw as i32, ph as i32);
    c.surface.commit();
    c.buffer = Some(buffer);
    Ok(())
}

fn memfd() -> Result<OwnedFd> {
    let fd = unsafe { libc::memfd_create(c"xr-warp-cover".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        bail!("memfd_create: {}", std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Black; in the middle a thin glasses outline, then the two lines. `s` = pixels per logical pixel.
pub fn paint(px: &mut [u8], w: usize, h: usize, s: f32, font: Option<&FontVec>) {
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0 - 24.0 * s);
    // Glasses: two rounded lenses and a bridge, 1.5 px strokes.
    let (lw, lh, gap, r, stroke) = (34.0 * s, 24.0 * s, 10.0 * s, 9.0 * s, 1.5 * s);
    let lenses = [(cx - gap / 2.0 - lw / 2.0, cy), (cx + gap / 2.0 + lw / 2.0, cy)];
    let icon = [99u8, 99, 102]; // #636366
    let (x0, x1) = ((cx - gap / 2.0 - lw - 8.0 * s).max(0.0) as usize, (cx + gap / 2.0 + lw + 8.0 * s).max(0.0) as usize);
    let (y0, y1) = ((cy - lh).max(0.0) as usize, (cy + lh).max(0.0) as usize);
    for y in y0..y1.min(h) {
        for x in x0..x1.min(w) {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut d = f32::MAX;
            for (lx, ly) in lenses {
                // Distance to a rounded rectangle's outline.
                let (qx, qy) = ((fx - lx).abs() - (lw / 2.0 - r), (fy - ly).abs() - (lh / 2.0 - r));
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
                let sd = outside + qx.max(qy).min(0.0) - r;
                d = d.min(sd.abs());
            }
            // The bridge: an arc between the lenses' inner tops.
            let (bx, by, br) = (cx, cy - lh / 2.0 + 6.0 * s, gap / 2.0 + 1.0 * s);
            if fy < by && (fx - bx).abs() <= gap / 2.0 + 1.0 * s {
                d = d.min((((fx - bx).powi(2) + (fy - by).powi(2)).sqrt() - br).abs());
            }
            let a = (stroke / 2.0 + 0.5 - d).clamp(0.0, 1.0);
            if a > 0.0 {
                blend(px, w, x, y, icon, a);
            }
        }
    }
    if let Some(f) = font {
        text_centered(px, (w, h), f, "Glasses in use", 17.0 * s, cy + lh + 30.0 * s, [142, 142, 147]);
        text_centered(px, (w, h), f, &format!("{ESCAPE_KEYS} to return"), 13.0 * s, cy + lh + 56.0 * s, [72, 72, 74]);
    }
}

fn blend(px: &mut [u8], w: usize, x: usize, y: usize, c: [u8; 3], a: f32) {
    let i = (y * w + x) * 4;
    // B G R X in memory.
    for (k, ch) in [(0, c[2]), (1, c[1]), (2, c[0])] {
        let bg = px[i + k] as f32;
        px[i + k] = (bg + (ch as f32 - bg) * a) as u8;
    }
}

fn text_centered(px: &mut [u8], (w, h): (usize, usize), font: &FontVec, s: &str, size: f32, baseline: f32, c: [u8; 3]) {
    let scale = PxScale::from(size);
    let sf = font.as_scaled(scale);
    let width: f32 = s.chars().map(|ch| sf.h_advance(font.glyph_id(ch))).sum();
    let mut x = (w as f32 - width) / 2.0;
    for ch in s.chars() {
        let id = font.glyph_id(ch);
        if let Some(o) = font.outline_glyph(id.with_scale_and_position(scale, point(x, baseline))) {
            let b = o.px_bounds();
            o.draw(|gx, gy, cov| {
                let (px_, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
                if px_ >= 0 && py >= 0 && (px_ as usize) < w && (py as usize) < h {
                    blend(px, w, px_ as usize, py as usize, c, cov.clamp(0.0, 1.0));
                }
            });
        }
        x += sf.h_advance(id);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for St {
    fn event(st: &mut Self, r: &wl_registry::WlRegistry, ev: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(r.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(r.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => st.layer_shell = Some(r.bind(name, version.min(4), qh, ())),
                "wl_output" => {
                    let o: wl_output::WlOutput = r.bind(name, version.min(4), qh, ());
                    st.outputs.push((o, String::new()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for St {
    fn event(st: &mut Self, o: &wl_output::WlOutput, ev: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = ev {
            if let Some(e) = st.outputs.iter_mut().find(|(x, _)| x == o) {
                e.1 = name;
            }
        }
    }
}

impl Dispatch<layer_surface::ZwlrLayerSurfaceV1, ()> for St {
    fn event(st: &mut Self, l: &layer_surface::ZwlrLayerSurfaceV1, ev: layer_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let layer_surface::Event::Configure { serial, width, height } = ev {
            l.ack_configure(serial);
            st.configures.push((l.id().protocol_id(), width, height));
        }
    }
}

macro_rules! ignore_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for St {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore_events!(wl_compositor::WlCompositor, wl_surface::WlSurface, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, layer_shell::ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    #[test]
    fn paints_something_in_the_middle_only() {
        let (w, h) = (800, 500);
        let mut px = vec![0u8; w * h * 4];
        super::paint(&mut px, w, h, 1.0, None);
        let lit = px.chunks(4).filter(|p| p[0] > 0).count();
        assert!(lit > 50 && lit < w * h / 50, "{lit}");
        assert_eq!(&px[0..4], &[0, 0, 0, 0]); // the corner stays black
    }
}
