//! Captures a monitor's picture (with the cursor) through `ext-image-copy-capture-v1` into shared memory,
//! one thread and Wayland connection per monitor (as xreal-spatial-desk's capture.c). A new frame comes
//! only when the monitor's picture changes.

use anyhow::{bail, Context, Result};
use memmap2::MmapMut;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1 as source_v1, ext_output_image_capture_source_manager_v1 as output_sources,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame_v1, ext_image_copy_capture_manager_v1 as copier_v1,
    ext_image_copy_capture_session_v1 as session_v1,
};

/// The newest picture of one monitor, handed from its capture thread to the renderer by swapping buffers.
#[derive(Default)]
pub struct Shared {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Bytes in memory are R G B A (else B G R A).
    pub rgba: bool,
    pub fresh: bool,
    pub frames: u64,
}

#[derive(Default)]
struct State {
    shm: Option<wl_shm::WlShm>,
    sources: Option<output_sources::ExtOutputImageCaptureSourceManagerV1>,
    copier: Option<copier_v1::ExtImageCopyCaptureManagerV1>,
    outputs: Vec<(wl_output::WlOutput, String)>,
    // Session constraints.
    want_w: u32,
    want_h: u32,
    formats: Vec<wl_shm::Format>,
    constraints_done: bool,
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
            self.constraints_done = false;
        }
    }
}

/// Preferred shm formats: 8-bit, little-endian words (memory order noted by `rgba`).
fn pick_format(formats: &[wl_shm::Format]) -> Option<(wl_shm::Format, bool)> {
    use wl_shm::Format::*;
    [(Xrgb8888, false), (Argb8888, false), (Xbgr8888, true), (Abgr8888, true)]
        .into_iter()
        .find(|(f, _)| formats.contains(f))
}

struct Buffer {
    buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    map: MmapMut,
    w: u32,
    h: u32,
    rgba: bool,
}

impl Buffer {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, w: u32, h: u32, format: wl_shm::Format, rgba: bool) -> Result<Buffer> {
        let size = (w * h * 4) as usize;
        let fd = unsafe { libc::memfd_create(c"xr-warp-capture".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            bail!("memfd_create failed");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let file = std::fs::File::from(fd);
        file.set_len(size as u64)?;
        let map = unsafe { MmapMut::map_mut(&file)? };
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let buffer = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, format, qh, ());
        Ok(Buffer { buffer, pool, map, w, h, rgba })
    }
    fn destroy(self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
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
                    Ok(()) => eprintln!("[capture {name}] stopped; starting again"),
                    Err(e) => eprintln!("[capture {name}] {e:#}; trying again"),
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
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
    let sources = st.sources.clone().context("the compositor has no ext-output-image-capture-source")?;
    let copier = st.copier.clone().context("the compositor has no ext-image-copy-capture")?;
    let output = st.outputs.iter().find(|(_, n)| n == name).map(|(o, _)| o.clone()).with_context(|| format!("no output {name}"))?;
    let source = sources.create_source(&output, &qh, ());
    let session = copier.create_session(&source, copier_v1::Options::PaintCursors, &qh, ());
    let mut buffer: Option<Buffer> = None;
    let mut back: Vec<u8> = vec![];
    let result = (|| -> Result<()> {
        while running.load(Ordering::Relaxed) {
            while !st.constraints_done && !st.stopped {
                queue.blocking_dispatch(&mut st)?;
            }
            if st.stopped {
                return Ok(());
            }
            let (format, rgba) = pick_format(&st.formats).with_context(|| format!("no 8-bit shm format among {:?}", st.formats))?;
            if buffer.as_ref().is_none_or(|b| b.w != st.want_w || b.h != st.want_h || b.rgba != rgba) {
                if let Some(b) = buffer.take() {
                    b.destroy();
                }
                buffer = Some(Buffer::new(&shm, &qh, st.want_w, st.want_h, format, rgba)?);
            }
            let b = buffer.as_ref().unwrap();
            st.ready = false;
            st.failed = None;
            let frame = session.create_frame(&qh, ());
            frame.attach_buffer(&b.buffer);
            frame.damage_buffer(0, 0, b.w as i32, b.h as i32);
            frame.capture();
            while !st.ready && st.failed.is_none() && !st.stopped {
                queue.blocking_dispatch(&mut st)?;
            }
            frame.destroy();
            if let Some(reason) = st.failed.take() {
                match reason {
                    WEnum::Value(frame_v1::FailureReason::BufferConstraints) => {
                        st.constraints_done = false; // new constraints follow
                        continue;
                    }
                    WEnum::Value(frame_v1::FailureReason::Stopped) => return Ok(()),
                    r => bail!("frame failed: {r:?}"),
                }
            }
            if st.ready {
                back.clear();
                back.extend_from_slice(&b.map[..]);
                let mut s = shared.lock().unwrap();
                std::mem::swap(&mut s.pixels, &mut back);
                s.width = b.w;
                s.height = b.h;
                s.rgba = b.rgba;
                s.fresh = true;
                s.frames += 1;
            }
        }
        Ok(())
    })();
    if let Some(b) = buffer.take() {
        b.destroy();
    }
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
                "ext_output_image_capture_source_manager_v1" => st.sources = Some(reg.bind(name, 1, qh, ())),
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
            session_v1::Event::Done => {
                st.constraints_done = true;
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
    output_sources::ExtOutputImageCaptureSourceManagerV1,
    source_v1::ExtImageCaptureSourceV1,
    copier_v1::ExtImageCopyCaptureManagerV1
);
