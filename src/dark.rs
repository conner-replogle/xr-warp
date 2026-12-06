//! The real monitors dark while they're mirrored in the glasses: each one's gamma ramp set to zero
//! (wlr-gamma-control). The panel shows black, but what Hyprland composites, which is what the
//! glasses capture, is untouched, so the monitors keep working as monitors: their workspaces, the
//! cursor, Super+number. The ramps belong to this process: when it stops or dies, Hyprland puts the
//! monitors' own back.

use anyhow::{bail, Context, Result};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use std::thread::JoinHandle;
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::gamma_control::v1::client::{zwlr_gamma_control_manager_v1 as manager, zwlr_gamma_control_v1 as gamma};

static HANDLE: Mutex<Option<(OwnedFd, JoinHandle<()>)>> = Mutex::new(None);

/// Gives the monitors their own gamma back immediately and waits for the Wayland thread to finish.
pub fn stop() {
    if let Some((wake, join)) = HANDLE.lock().unwrap().take() {
        let one: u64 = 1;
        unsafe {
            libc::write(wake.as_raw_fd(), (&one as *const u64).cast(), 8);
        }
        let _ = join.join();
    }
}

#[derive(Default)]
struct St {
    manager: Option<manager::ZwlrGammaControlManagerV1>,
    outputs: Vec<(wl_output::WlOutput, String)>,
    /// (control id, ramp size) to set; ids that failed.
    sizes: Vec<(u32, u32)>,
    failed: Vec<u32>,
}

/// Darkens the outputs named until `stop()`.
pub fn start(outputs: Vec<String>) -> Result<()> {
    stop();
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue::<St>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut st = St::default();
    queue.roundtrip(&mut st)?;
    queue.roundtrip(&mut st)?;
    let mgr = st.manager.clone().context("Hyprland offers no gamma control (wlr-gamma-control)")?;
    let mut controls: Vec<(gamma::ZwlrGammaControlV1, String)> = vec![];
    for name in outputs {
        let Some(out) = st.outputs.iter().find(|(_, n)| *n == name).map(|(o, _)| o.clone()) else {
            eprintln!("[dark] no Wayland output {name}");
            continue;
        };
        controls.push((mgr.get_gamma_control(&out, &qh, ()), name));
    }
    queue.roundtrip(&mut st)?;
    let raw_efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw_efd < 0 {
        bail!("eventfd: {}", std::io::Error::last_os_error());
    }
    let wake = unsafe { OwnedFd::from_raw_fd(raw_efd) };
    let thread_wake = wake.try_clone()?;
    let join = std::thread::Builder::new().name("xr.dark".into()).spawn(move || {
        let wl_fd = conn.as_fd().as_raw_fd();
        let w_fd = thread_wake.as_raw_fd();
        loop {
            let _ = queue.dispatch_pending(&mut st);
            for (id, size) in std::mem::take(&mut st.sizes) {
                if let Some((c, name)) = controls.iter().find(|(c, _)| c.id().protocol_id() == id) {
                    match black_ramp(size) {
                        Ok(f) => {
                            c.set_gamma(f.as_fd());
                            eprintln!("[dark] {name} dark");
                        }
                        Err(e) => eprintln!("[dark] {name}: {e:#}"),
                    }
                }
            }
            for id in std::mem::take(&mut st.failed) {
                if let Some((_, name)) = controls.iter().find(|(c, _)| c.id().protocol_id() == id) {
                    eprintln!("[dark] {name}: Hyprland refused its gamma (another program holds it, or the output has none)");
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
        for (c, _) in &controls {
            c.destroy();
        }
        let _ = conn.flush();
    })?;
    *HANDLE.lock().unwrap() = Some((wake, join));
    Ok(())
}

/// Red, green and blue ramps of `size` 16-bit entries, all zero, in a memfd.
fn black_ramp(size: u32) -> Result<OwnedFd> {
    let fd = unsafe { libc::memfd_create(c"xr-warp-dark".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        bail!("memfd_create: {}", std::io::Error::last_os_error());
    }
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    // A fresh memfd extended with ftruncate is already zero-filled at offset 0.
    file.set_len(size as u64 * 3 * 2)?;
    Ok(OwnedFd::from(file))
}

impl Dispatch<wl_registry::WlRegistry, ()> for St {
    fn event(st: &mut Self, r: &wl_registry::WlRegistry, ev: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "zwlr_gamma_control_manager_v1" => st.manager = Some(r.bind(name, 1, qh, ())),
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

impl Dispatch<gamma::ZwlrGammaControlV1, ()> for St {
    fn event(st: &mut Self, c: &gamma::ZwlrGammaControlV1, ev: gamma::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            gamma::Event::GammaSize { size } => st.sizes.push((c.id().protocol_id(), size)),
            gamma::Event::Failed => st.failed.push(c.id().protocol_id()),
            _ => {}
        }
    }
}

impl Dispatch<manager::ZwlrGammaControlManagerV1, ()> for St {
    fn event(_: &mut Self, _: &manager::ZwlrGammaControlManagerV1, _: manager::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

#[cfg(test)]
mod tests {
    #[test]
    fn ramp_is_three_zeroed_tables() {
        use std::io::Read;
        let fd = super::black_ramp(256).unwrap();
        let mut b = vec![];
        std::fs::File::from(fd).read_to_end(&mut b).unwrap();
        assert_eq!(b.len(), 256 * 3 * 2);
        assert!(b.iter().all(|x| *x == 0));
    }
}
