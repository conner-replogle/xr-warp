//! Captures a monitor's picture (with the cursor) through `ext-image-copy-capture-v1`, one thread and
//! Wayland connection per monitor. A new frame comes only when the monitor's picture changes.
//!
//! Or one window (`window:<address>`, Hyprland's address as `hyprctl clients` gives it): a toplevel
//! source (`ext-foreign-toplevel-image-capture-source`) for the `ext-foreign-toplevel-list` handle whose
//! identifier names that window; Hyprland puts the window's address in it. Without the cursor (the
//! space draws its own over windows).
//!
//! Zero copy when the compositor offers dmabufs: four GPU buffers (GBM) in rotation; the renderer imports
//! each once (EGL) and copies the newest on the GPU. Otherwise (or if the renderer can't import them)
//! three rotating shared-memory buffers uploaded straight from their mmap (zero full-frame CPU copy).

use anyhow::{bail, Context, Result};
use memmap2::MmapMut;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{ext_foreign_toplevel_handle_v1 as handle_v1, ext_foreign_toplevel_list_v1 as list_v1};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1 as toplevel_sources, ext_image_capture_source_v1 as source_v1,
    ext_output_image_capture_source_manager_v1 as output_sources,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame_v1, ext_image_copy_capture_manager_v1 as copier_v1,
    ext_image_copy_capture_session_v1 as session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1 as dmabuf_params, zwp_linux_dmabuf_v1 as linux_dmabuf};

/// One GPU buffer the compositor copies a monitor into, as the renderer needs it to import it.
pub struct Dmabuf {
    /// Unique for the process: the renderer keeps one import per id.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    /// (fd, offset, stride) per plane.
    pub planes: Vec<(OwnedFd, u32, u32)>,
}

/// One shared-memory capture buffer, read directly by the renderer without an intermediate copy.
pub struct ShmBuf {
    pub map: MmapMut,
    pub width: u32,
    pub height: u32,
    pub rgba: bool,
}

/// The newest picture of one monitor, handed from its capture thread to the renderer.
#[derive(Default)]
pub struct Shared {
    /// Shared-memory path: the mmap holding the newest picture.
    pub shm: Option<Arc<ShmBuf>>,
    pub width: u32,
    pub height: u32,
    /// Zero-copy path: the buffer holding the newest picture.
    pub dmabuf: Option<Arc<Dmabuf>>,
    /// Incremented whenever the capture buffer pool is recreated (so the renderer drops old imports).
    pub pool_gen: u64,
    /// The renderer couldn't import a dmabuf: use shared memory from now on.
    pub dmabuf_broken: bool,
    pub frames: u64,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    dmabuf: Option<linux_dmabuf::ZwpLinuxDmabufV1>,
    sources: Option<output_sources::ExtOutputImageCaptureSourceManagerV1>,
    toplevel_sources: Option<toplevel_sources::ExtForeignToplevelImageCaptureSourceManagerV1>,
    toplevels: Option<list_v1::ExtForeignToplevelListV1>,
    /// Toplevel handles and their identifiers (cleared once the target source is created).
    handles: Vec<(handle_v1::ExtForeignToplevelHandleV1, String)>,
    copier: Option<copier_v1::ExtImageCopyCaptureManagerV1>,
    outputs: Vec<(wl_output::WlOutput, String)>,
    // Session constraints, a batch ending with done.
    want_w: u32,
    want_h: u32,
    formats: Vec<wl_shm::Format>,
    dmabuf_device: Option<libc::dev_t>,
    dmabuf_formats: Vec<(u32, Vec<u64>)>,
    constraints_gen: u64,
    batch_open: bool,
    stopped: bool,
    // Current frame.
    ready: bool,
    failed: Option<WEnum<frame_v1::FailureReason>>,
}

impl State {
    fn new_batch(&mut self) {
        if !self.batch_open {
            self.batch_open = true;
            self.formats.clear();
            self.dmabuf_formats.clear();
            self.dmabuf_device = None;
        }
    }
}

/// Preferred shm formats: 8-bit, little-endian words (memory order noted by `rgba`).
fn pick_format(formats: &[wl_shm::Format]) -> Option<(wl_shm::Format, bool)> {
    use wl_shm::Format::*;
    [(Xrgb8888, false), (Argb8888, false), (Xbgr8888, true), (Abgr8888, true)].into_iter().find(|(f, _)| formats.contains(f))
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16 | (s[3] as u32) << 24
}
const DMABUF_FORMATS: [u32; 4] = [fourcc(b"XR24"), fourcc(b"AR24"), fourcc(b"XB24"), fourcc(b"AB24")];
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The render node of a DRM device (dev_t of its primary or render node).
fn render_node(dev: libc::dev_t) -> Option<std::path::PathBuf> {
    let (maj, min) = (libc::major(dev), libc::minor(dev));
    let dir = format!("/sys/dev/char/{maj}:{min}/device/drm");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.starts_with("renderD"))
        .map(|n| std::path::PathBuf::from("/dev/dri").join(n))
}

enum Buffer {
    Shm { buffer: wl_buffer::WlBuffer, pool: wl_shm_pool::WlShmPool, shm: Arc<ShmBuf> },
    Gpu { buffer: wl_buffer::WlBuffer, dmabuf: Arc<Dmabuf> },
}

impl Buffer {
    fn wl(&self) -> &wl_buffer::WlBuffer {
        match self {
            Buffer::Shm { buffer, .. } | Buffer::Gpu { buffer, .. } => buffer,
        }
    }
    fn is_free(&self) -> bool {
        match self {
            Buffer::Shm { shm, .. } => Arc::strong_count(shm) == 1,
            Buffer::Gpu { dmabuf, .. } => Arc::strong_count(dmabuf) == 1,
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        match self {
            Buffer::Shm { buffer, pool, .. } => {
                buffer.destroy();
                pool.destroy();
            }
            Buffer::Gpu { buffer, .. } => buffer.destroy(),
        }
    }
}

fn shm_buffer(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, w: u32, h: u32, format: wl_shm::Format, rgba: bool) -> Result<Buffer> {
    let size = (w * h * 4) as usize;
    let fd = unsafe { libc::memfd_create(c"xr-warp-capture".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        bail!("memfd_create failed");
    }
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(size as u64)?;
    let map = unsafe { MmapMut::map_mut(&file)? };
    let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, format, qh, ());
    Ok(Buffer::Shm { buffer, pool, shm: Arc::new(ShmBuf { map, width: w, height: h, rgba }) })
}

fn gpu_buffer(
    gbm: &gbm::Device<std::fs::File>,
    dmabuf: &linux_dmabuf::ZwpLinuxDmabufV1,
    qh: &QueueHandle<State>,
    w: u32,
    h: u32,
    format: u32,
    modifiers: &[u64],
) -> Result<Buffer> {
    let fmt = drm_fourcc::DrmFourcc::try_from(format).map_err(|_| anyhow::anyhow!("unknown format {format:#x}"))?;
    let usable: Vec<u64> = modifiers.iter().copied().filter(|&m| m != MOD_INVALID).collect();
    let bo: gbm::BufferObject<()> = if usable.is_empty() {
        gbm.create_buffer_object(w, h, fmt, gbm::BufferObjectFlags::RENDERING)?
    } else {
        gbm.create_buffer_object_with_modifiers2(w, h, fmt, usable.into_iter().map(drm_fourcc::DrmModifier::from), gbm::BufferObjectFlags::RENDERING)?
    };
    let modifier: u64 = bo.modifier().into();
    let params = dmabuf.create_params(qh, ());
    let mut planes = vec![];
    for i in 0..bo.plane_count() as i32 {
        let fd = bo.fd_for_plane(i).map_err(|e| anyhow::anyhow!("dmabuf fd: {e:?}"))?;
        let (offset, stride) = (bo.offset(i), bo.stride_for_plane(i));
        params.add(fd.as_fd(), i as u32, offset, stride, (modifier >> 32) as u32, modifier as u32);
        planes.push((fd, offset, stride));
    }
    let buffer = params.create_immed(w as i32, h as i32, format, dmabuf_params::Flags::empty(), qh, ());
    params.destroy();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    // The buffer object itself can go: the fds hold the memory.
    Ok(Buffer::Gpu { buffer, dmabuf: Arc::new(Dmabuf { id, width: w, height: h, fourcc: format, modifier, planes }) })
}

/// Dispatches Wayland events while checking `running`, waking at least every 100 ms so static
/// outputs stop promptly without leaking threads or VRAM.
fn dispatch_step(conn: &Connection, queue: &mut EventQueue<State>, st: &mut State, running: &AtomicBool) -> Result<bool> {
    queue.dispatch_pending(st)?;
    conn.flush()?;
    if !running.load(Ordering::Relaxed) {
        return Ok(false);
    }
    if let Some(guard) = queue.prepare_read() {
        let mut pfd = libc::pollfd { fd: conn.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, 100) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e.into());
            }
            return Ok(true);
        }
        if r == 0 {
            return Ok(true);
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            bail!("Wayland connection closed");
        }
        guard.read()?;
        queue.dispatch_pending(st)?;
    }
    Ok(true)
}

/// Starts capturing the output named `name`; its pictures appear in the returned `Shared`.
pub fn start(name: String, running: Arc<AtomicBool>) -> Arc<Mutex<Shared>> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let out = shared.clone();
    std::thread::Builder::new()
        .name(format!("xr.capture.{name}"))
        .spawn(move || {
            while running.load(Ordering::Relaxed) {
                match capture(&name, &out, &running) {
                    Ok(()) if running.load(Ordering::Relaxed) => eprintln!("[capture {name}] stopped; starting again"),
                    Ok(()) => break,
                    Err(e) if running.load(Ordering::Relaxed) => eprintln!("[capture {name}] {e:#}; trying again"),
                    Err(_) => break,
                }
                for _ in 0..10 {
                    if !running.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        })
        .unwrap();
    shared
}

fn capture(name: &str, shared: &Arc<Mutex<Shared>>, running: &AtomicBool) -> Result<()> {
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut st = State::default();
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?; // output names
    let shm = st.shm.clone().context("no wl_shm")?;
    let copier = st.copier.clone().context("the compositor has no ext-image-copy-capture")?;
    let (source, options) = match name.strip_prefix("window:") {
        Some(address) => {
            let sources = st.toplevel_sources.clone().context("the compositor has no ext-foreign-toplevel-image-capture-source")?;
            st.toplevels.as_ref().context("the compositor has no ext-foreign-toplevel-list")?;
            queue.roundtrip(&mut st)?; // the handles' identifiers
            // Hyprland names a toplevel handle by the window's stable id (`hyprctl clients`).
            let want = crate::hypr::clients()?
                .into_iter()
                .find(|c| c.address == address)
                .map(|c| c.stable_id)
                .filter(|id| !id.is_empty())
                .with_context(|| format!("no window {address}"))?;
            let handle = st
                .handles
                .iter()
                .find(|(_, id)| id.eq_ignore_ascii_case(&want))
                .map(|(h, _)| h.clone())
                .with_context(|| format!("no toplevel for window {address} (stable id {want}; identifiers: {})", st.handles.iter().map(|h| h.1.as_str()).collect::<Vec<_>>().join(" ")))?;
            let src = sources.create_source(&handle, &qh, ());
            // Release the toplevel list & handles so we don't accumulate every future window opened.
            if let Some(list) = st.toplevels.take() {
                list.stop();
            }
            for (h, _) in st.handles.drain(..) {
                h.destroy();
            }
            (src, copier_v1::Options::empty())
        }
        None => {
            if let Some(list) = st.toplevels.take() {
                list.stop();
            }
            for (h, _) in st.handles.drain(..) {
                h.destroy();
            }
            let sources = st.sources.clone().context("the compositor has no ext-output-image-capture-source")?;
            let output = st.outputs.iter().find(|(_, n)| n == name).map(|(o, _)| o.clone()).with_context(|| format!("no output {name}"))?;
            (sources.create_source(&output, &qh, ()), copier_v1::Options::PaintCursors)
        }
    };
    let session = copier.create_session(&source, options, &qh, ());
    let mut buffers: Vec<Buffer> = vec![];
    let mut next = 0usize;
    let mut gbm: Option<(libc::dev_t, gbm::Device<std::fs::File>)> = None;
    let mut used_gen = 0u64;
    let mut said = String::new();
    let result = (|| -> Result<()> {
        while running.load(Ordering::Relaxed) {
            while st.constraints_gen == 0 && !st.stopped && running.load(Ordering::Relaxed) {
                if !dispatch_step(&conn, &mut queue, &mut st, running)? {
                    return Ok(());
                }
            }
            if st.stopped || !running.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (w, h) = (st.want_w, st.want_h);
            if w == 0 || h == 0 {
                let cur = st.constraints_gen;
                while st.constraints_gen == cur && !st.stopped && running.load(Ordering::Relaxed) {
                    if !dispatch_step(&conn, &mut queue, &mut st, running)? {
                        return Ok(());
                    }
                }
                continue;
            }
            let broken = shared.lock().unwrap().dmabuf_broken;
            let need_new = buffers.is_empty()
                || used_gen != st.constraints_gen
                || matches!(buffers.first(), Some(Buffer::Gpu { .. }) if broken);
            if need_new {
                buffers.clear();
                used_gen = st.constraints_gen;
                // Zero copy if offered and it works; else rotating shared memory buffers.
                let gpu = (|| -> Result<Vec<Buffer>> {
                    if broken {
                        bail!("the renderer can't import dmabufs");
                    }
                    let dev = st.dmabuf_device.context("no dmabuf device offered")?;
                    let dmabuf = st.dmabuf.clone().context("no zwp_linux_dmabuf_v1")?;
                    let (format, mods) = DMABUF_FORMATS
                        .iter()
                        .find_map(|f| st.dmabuf_formats.iter().find(|(g, _)| g == f))
                        .cloned()
                        .context("no 8-bit dmabuf format offered")?;
                    if gbm.as_ref().is_none_or(|(d, _)| *d != dev) {
                        let node = render_node(dev).context("no render node for the dmabuf device")?;
                        let f = std::fs::OpenOptions::new().read(true).write(true).open(&node).with_context(|| format!("opening {}", node.display()))?;
                        gbm = Some((dev, gbm::Device::new(f)?));
                    }
                    let g = &gbm.as_ref().unwrap().1;
                    // 4 buffers: 1 latest in Shared, <=1 being blitted by Renderer, >=2 free for compositor.
                    (0..4).map(|_| gpu_buffer(g, &dmabuf, &qh, w, h, format, &mods)).collect()
                })();
                buffers = match gpu {
                    Ok(b) => {
                        let msg = format!("zero copy: {w}x{h} dmabufs");
                        if msg != said {
                            eprintln!("[capture {name}] {msg}");
                            said = msg;
                        }
                        b
                    }
                    Err(e) => {
                        let (format, rgba) = pick_format(&st.formats).with_context(|| format!("no 8-bit shm format among {:?}", st.formats))?;
                        let msg = format!("shared memory {w}x{h} ({e:#})");
                        if msg != said {
                            eprintln!("[capture {name}] {msg}");
                            said = msg;
                        }
                        (0..3).map(|_| shm_buffer(&shm, &qh, w, h, format, rgba)).collect::<Result<Vec<_>>>()?
                    }
                };
                let mut s = shared.lock().unwrap();
                s.pool_gen = s.pool_gen.wrapping_add(1);
                s.dmabuf = None;
                s.shm = None;
            }
            // Pick a buffer that neither Shared nor Renderer is currently holding.
            let nbuf = buffers.len();
            let idx = (0..nbuf)
                .map(|off| (next + off) % nbuf)
                .find(|&i| buffers[i].is_free())
                .unwrap_or(next % nbuf);
            let b = &buffers[idx];
            st.ready = false;
            st.failed = None;
            let frame = session.create_frame(&qh, ());
            frame.attach_buffer(b.wl());
            frame.damage_buffer(0, 0, w as i32, h as i32);
            frame.capture();
            while !st.ready && st.failed.is_none() && !st.stopped && running.load(Ordering::Relaxed) {
                if !dispatch_step(&conn, &mut queue, &mut st, running)? {
                    break;
                }
            }
            frame.destroy();
            if !running.load(Ordering::Relaxed) || st.stopped {
                return Ok(());
            }
            if let Some(reason) = st.failed.take() {
                match reason {
                    WEnum::Value(frame_v1::FailureReason::BufferConstraints) => {
                        // Only wait for a new constraints Done if one hasn't already arrived!
                        while st.constraints_gen == used_gen && !st.stopped && running.load(Ordering::Relaxed) {
                            if !dispatch_step(&conn, &mut queue, &mut st, running)? {
                                return Ok(());
                            }
                        }
                        continue;
                    }
                    WEnum::Value(frame_v1::FailureReason::Stopped) => return Ok(()),
                    r => bail!("frame failed: {r:?}"),
                }
            }
            if !st.ready {
                continue;
            }
            next = (idx + 1) % nbuf;
            match b {
                Buffer::Gpu { dmabuf, .. } => {
                    let mut s = shared.lock().unwrap();
                    s.dmabuf = Some(dmabuf.clone());
                    s.shm = None;
                    s.width = w;
                    s.height = h;
                    s.frames += 1;
                }
                Buffer::Shm { shm, .. } => {
                    let mut s = shared.lock().unwrap();
                    s.shm = Some(shm.clone());
                    s.dmabuf = None;
                    s.width = w;
                    s.height = h;
                    s.frames += 1;
                }
            }
        }
        Ok(())
    })();
    buffers.clear();
    session.destroy();
    source.destroy();
    let _ = conn.flush();
    result
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(st: &mut Self, reg: &wl_registry::WlRegistry, ev: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "zwp_linux_dmabuf_v1" if version >= 3 => st.dmabuf = Some(reg.bind(name, 3, qh, ())),
                "ext_output_image_capture_source_manager_v1" => st.sources = Some(reg.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_image_capture_source_manager_v1" => st.toplevel_sources = Some(reg.bind(name, 1, qh, ())),
                "ext_foreign_toplevel_list_v1" => st.toplevels = Some(reg.bind(name, 1, qh, ())),
                "ext_image_copy_capture_manager_v1" => st.copier = Some(reg.bind(name, 1, qh, ())),
                "wl_output" if version >= 4 => {
                    let o = reg.bind(name, 4, qh, ());
                    st.outputs.push((o, String::new()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(st: &mut Self, o: &wl_output::WlOutput, ev: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = ev {
            if let Some(e) = st.outputs.iter_mut().find(|(x, _)| x == o) {
                e.1 = name;
            }
        }
    }
}

impl Dispatch<session_v1::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(st: &mut Self, _: &session_v1::ExtImageCopyCaptureSessionV1, ev: session_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            // A batch of constraints (in any order) ends with done; the next batch replaces it.
            session_v1::Event::BufferSize { width, height } => {
                st.new_batch();
                st.want_w = width;
                st.want_h = height;
            }
            session_v1::Event::ShmFormat { format: WEnum::Value(f) } => {
                st.new_batch();
                st.formats.push(f);
            }
            session_v1::Event::DmabufDevice { device } => {
                st.new_batch();
                if device.len() == std::mem::size_of::<libc::dev_t>() {
                    st.dmabuf_device = Some(libc::dev_t::from_ne_bytes(device.try_into().unwrap()));
                }
            }
            session_v1::Event::DmabufFormat { format, modifiers } => {
                st.new_batch();
                let mods = modifiers.as_chunks::<8>().0.iter().map(|c| u64::from_ne_bytes(*c)).collect();
                st.dmabuf_formats.push((format, mods));
            }
            session_v1::Event::Done => {
                st.constraints_gen = st.constraints_gen.wrapping_add(1).max(1);
                st.batch_open = false;
            }
            session_v1::Event::Stopped => st.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame_v1::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(st: &mut Self, _: &frame_v1::ExtImageCopyCaptureFrameV1, ev: frame_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            frame_v1::Event::Ready => st.ready = true,
            frame_v1::Event::Failed { reason } => st.failed = Some(reason),
            _ => {}
        }
    }
}

impl Dispatch<list_v1::ExtForeignToplevelListV1, ()> for State {
    fn event(st: &mut Self, _: &list_v1::ExtForeignToplevelListV1, ev: list_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let list_v1::Event::Toplevel { toplevel } = ev {
            st.handles.push((toplevel, String::new()));
        }
    }
    wayland_client::event_created_child!(State, list_v1::ExtForeignToplevelListV1, [
        list_v1::EVT_TOPLEVEL_OPCODE => (handle_v1::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<handle_v1::ExtForeignToplevelHandleV1, ()> for State {
    fn event(st: &mut Self, h: &handle_v1::ExtForeignToplevelHandleV1, ev: handle_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let handle_v1::Event::Identifier { identifier } = ev {
            if let Some(e) = st.handles.iter_mut().find(|(x, _)| x == h) {
                e.1 = identifier;
            }
        }
    }
}

macro_rules! ignore_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore_events!(
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    linux_dmabuf::ZwpLinuxDmabufV1,
    dmabuf_params::ZwpLinuxBufferParamsV1,
    output_sources::ExtOutputImageCaptureSourceManagerV1,
    toplevel_sources::ExtForeignToplevelImageCaptureSourceManagerV1,
    source_v1::ExtImageCaptureSourceV1,
    copier_v1::ExtImageCopyCaptureManagerV1
);
