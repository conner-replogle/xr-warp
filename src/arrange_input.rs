//! The mouse in the space between the screens (fallback when the Hyprland plugin isn't loaded):
//! a transparent surface over the glasses' output (the top layer; not the keyboard, which stays with
//! your window), made once. `grab(true)` locks the pointer on it and hides it, and its raw motion,
//! buttons and wheel come out of `rx`; `grab(false)` lets it go, so the cursor can be put back on a
//! screen at once. The world cursor is drawn by the renderer.

use anyhow::{bail, Context, Result};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::pointer_constraints::zv1::client::{zwp_locked_pointer_v1, zwp_pointer_constraints_v1 as constraints};
use wayland_protocols::wp::relative_pointer::zv1::client::{zwp_relative_pointer_manager_v1 as relmgr, zwp_relative_pointer_v1 as relptr};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as layer_shell, zwlr_layer_surface_v1 as layer_surface};

/// Linux input codes (evdev) of the keys arranging uses.
pub const BUTTON_LEFT: u32 = 0x110;
pub const BUTTON_RIGHT: u32 = 0x111;
pub const MOD_SHIFT: u32 = crate::mouse::MOD_SHIFT;
pub const MOD_CTRL: u32 = crate::mouse::MOD_CTRL;

#[derive(Debug, Clone, Copy)]
pub enum Ev {
    /// Mouse motion, pixels (accelerated as the desktop has it).
    Motion(f64, f64),
    Button { button: u32, pressed: bool },
    /// Wheel, notches (down +).
    Wheel(f64),
    /// Modifiers held (only scripted: the surface doesn't take the keyboard, so keys go on to the
    /// window that had them).
    Mods(u32),
    /// The compositor took the surface away.
    Closed,
}

pub struct Input {
    stop: Arc<AtomicBool>,
    wake: OwnedFd,
    pub rx: Receiver<Ev>,
    /// The pointer is locked on the surface (motion is ours, the real cursor stays put).
    pub locked: Arc<AtomicBool>,
    want: Arc<AtomicBool>,
}

impl Input {
    fn poke(&self) {
        let one: u64 = 1;
        unsafe {
            libc::write(self.wake.as_raw_fd(), (&one as *const u64).cast(), 8);
        }
    }
    /// Takes the mouse (locks it on the surface) or lets it go.
    pub fn grab(&self, on: bool) {
        let prev = self.want.swap(on, Ordering::Relaxed);
        if !on {
            self.locked.store(false, Ordering::Relaxed);
        }
        if prev != on {
            self.poke();
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.poke();
    }
}

#[derive(Default)]
struct St {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<layer_shell::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    seat: Option<wl_seat::WlSeat>,
    relmgr: Option<relmgr::ZwpRelativePointerManagerV1>,
    constraints: Option<constraints::ZwpPointerConstraintsV1>,
    outputs: Vec<(wl_output::WlOutput, String)>,
    configured: Option<(u32, u32)>,
    closed: bool,
    tx: Option<Sender<Ev>>,
    locked: Arc<AtomicBool>,
    want: Arc<AtomicBool>,
}

impl St {
    /// Only while the mouse is taken (else it's for the windows).
    fn send(&self, e: Ev) {
        if !self.want.load(Ordering::Relaxed) && !matches!(e, Ev::Closed) {
            return;
        }
        if let Some(t) = &self.tx {
            let _ = t.send(e);
        }
    }
}

/// The surface over output `output` (the mouse not taken yet), until the returned `Input` is dropped.
pub fn start(output: &str) -> Result<Input> {
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue::<St>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let (tx, rx) = channel();
    let mut st = St { tx: Some(tx), ..Default::default() };
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?;
    let compositor = st.compositor.clone().context("no wl_compositor")?;
    let shell = st.layer_shell.clone().context("no wlr-layer-shell")?;
    let seat = st.seat.clone().context("no wl_seat")?;
    let viewporter = st.viewporter.clone().context("no wp_viewporter")?;
    let relmgr = st.relmgr.clone().context("no relative pointer (zwp_relative_pointer_manager_v1)")?;
    let cons = st.constraints.clone().context("no pointer constraints (zwp_pointer_constraints_v1)")?;
    let out = st.outputs.iter().find(|(_, n)| n == output).map(|(o, _)| o.clone()).with_context(|| format!("no Wayland output {output}"))?;

    let surface = compositor.create_surface(&qh, ());
    let layer = shell.get_layer_surface(&surface, Some(&out), layer_shell::Layer::Overlay, "xr-warp-arrange".into(), &qh, ());
    use layer_surface::Anchor;
    layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(layer_surface::KeyboardInteractivity::None);
    surface.commit();
    while st.configured.is_none() && !st.closed {
        queue.blocking_dispatch(&mut st)?;
    }
    let (w, h) = st.configured.context("the arrange surface was closed")?;
    // One transparent pixel stretched over the output: there to take input, seen as nothing.
    let fd = {
        let fd = unsafe { libc::memfd_create(c"xr-warp-arrange".as_ptr(), libc::MFD_CLOEXEC) };
        anyhow::ensure!(fd >= 0, "memfd_create");
        let f = unsafe { std::fs::File::from_raw_fd(fd) };
        f.set_len(4)?;
        f
    };
    let pool = st.shm.as_ref().context("no wl_shm")?.create_pool(fd.as_fd(), 4, &qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, ());
    pool.destroy();
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    viewport.set_destination(w as i32, h as i32);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, 1, 1);
    surface.commit();

    let pointer = seat.get_pointer(&qh, ());
    let relative = relmgr.get_relative_pointer(&pointer, &qh, ());
    let locked = st.locked.clone();
    let want = st.want.clone();
    conn.flush()?;

    let raw_efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw_efd < 0 {
        bail!("eventfd: {}", std::io::Error::last_os_error());
    }
    let wake = unsafe { OwnedFd::from_raw_fd(raw_efd) };
    let thread_wake = wake.try_clone()?;

    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    std::thread::Builder::new().name("xr.arrange-input".into()).spawn(move || {
        let wl_fd = conn.as_fd().as_raw_fd();
        let w_fd = thread_wake.as_raw_fd();
        let mut lock: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1> = None;
        while !stopping.load(Ordering::Relaxed) && !st.closed {
            // The lock made or let go as asked.
            let want = st.want.load(Ordering::Relaxed);
            if want && lock.is_none() {
                lock = Some(cons.lock_pointer(&surface, &pointer, None, constraints::Lifetime::Persistent, &qh, ()));
            } else if !want {
                if let Some(l) = lock.take() {
                    l.destroy();
                    st.locked.store(false, Ordering::Relaxed);
                }
            }
            let _ = queue.dispatch_pending(&mut st);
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
                if pfds[1].revents & libc::POLLIN != 0 {
                    let mut drain = 0u64;
                    unsafe {
                        libc::read(w_fd, (&mut drain as *mut u64).cast(), 8);
                    }
                }
                if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    drop(guard);
                    break;
                }
                if pfds[0].revents & libc::POLLIN != 0 && guard.read().is_err() {
                    break;
                }
            }
        }
        if st.closed {
            st.send(Ev::Closed);
        }
        if let Some(l) = lock {
            l.destroy();
        }
        relative.destroy();
        pointer.release();
        viewport.destroy();
        layer.destroy();
        surface.destroy();
        buffer.destroy();
        let _ = conn.flush();
    })?;
    Ok(Input { stop, wake, rx, locked, want })
}

impl Dispatch<wl_registry::WlRegistry, ()> for St {
    fn event(st: &mut Self, r: &wl_registry::WlRegistry, ev: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(r.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(r.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => st.layer_shell = Some(r.bind(name, version.min(4), qh, ())),
                "wp_viewporter" => st.viewporter = Some(r.bind(name, 1, qh, ())),
                "wl_seat" if st.seat.is_none() => st.seat = Some(r.bind(name, version.min(5), qh, ())),
                "zwp_relative_pointer_manager_v1" => st.relmgr = Some(r.bind(name, 1, qh, ())),
                "zwp_pointer_constraints_v1" => st.constraints = Some(r.bind(name, 1, qh, ())),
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
        match ev {
            layer_surface::Event::Configure { serial, width, height } => {
                l.ack_configure(serial);
                st.configured.get_or_insert((width, height));
            }
            layer_surface::Event::Closed => st.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for St {
    fn event(st: &mut Self, p: &wl_pointer::WlPointer, ev: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            // Hidden: the renderer draws the world cursor.
            wl_pointer::Event::Enter { serial, .. } => p.set_cursor(serial, None, 0, 0),
            wl_pointer::Event::Button { button, state, .. } => {
                st.send(Ev::Button { button, pressed: matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed)) });
            }
            wl_pointer::Event::Axis { axis: WEnum::Value(wl_pointer::Axis::VerticalScroll), value, .. } => st.send(Ev::Wheel(value / 15.0)),
            _ => {}
        }
    }
}

impl Dispatch<relptr::ZwpRelativePointerV1, ()> for St {
    fn event(st: &mut Self, _: &relptr::ZwpRelativePointerV1, ev: relptr::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let relptr::Event::RelativeMotion { dx, dy, .. } = ev {
            st.send(Ev::Motion(dx, dy));
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for St {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

macro_rules! ignore_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for St {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore_events!(
    wl_compositor::WlCompositor,
    wl_surface::WlSurface,
    wl_region::WlRegion,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wp_viewporter::WpViewporter,
    wp_viewport::WpViewport,
    layer_shell::ZwlrLayerShellV1,
    relmgr::ZwpRelativePointerManagerV1,
    constraints::ZwpPointerConstraintsV1
);

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for St {
    fn event(st: &mut Self, _: &zwp_locked_pointer_v1::ZwpLockedPointerV1, ev: zwp_locked_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            zwp_locked_pointer_v1::Event::Locked => st.locked.store(true, Ordering::Relaxed),
            zwp_locked_pointer_v1::Event::Unlocked => st.locked.store(false, Ordering::Relaxed),
            _ => {}
        }
    }
}
