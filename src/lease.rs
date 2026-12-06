//! DRM lease of the glasses connector from the running Wayland compositor
//! (`wp_drm_lease_v1`). The compositor stays DRM master of the GPU and keeps driving
//! the desktop; we get a DRM fd that is master over exactly the leased connector +
//! a CRTC + a primary plane, and do atomic KMS on it directly. No compositor frame
//! queue in the path.
//!
//! Only connectors the kernel marks `non-desktop` are offered (see `edid.rs` and
//! scripts/edid-override.sh for the 1S). Hyprland (aquamarine) reads `non-desktop` only when a
//! connector connects, so after loading the override the script simulates a replug.
//!
//! The lease lives as long as the Wayland connection and the `wp_drm_lease_v1`
//! object: `Lease` keeps both, and a watcher thread flips `revoked` if the compositor
//! ends it.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Arc;
use std::thread::JoinHandle;
use wayland_client::protocol::wl_registry;
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::drm_lease::v1::client::{
    wp_drm_lease_connector_v1::{self, WpDrmLeaseConnectorV1},
    wp_drm_lease_device_v1::{self, WpDrmLeaseDeviceV1},
    wp_drm_lease_request_v1::WpDrmLeaseRequestV1,
    wp_drm_lease_v1::{self, WpDrmLeaseV1},
};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Offer {
    pub name: String,
    pub description: String,
    pub connector_id: u32,
    pub withdrawn: bool,
    pub device: usize,
}

struct ConnData {
    device: usize,
    obj: WpDrmLeaseConnectorV1,
    info: Offer,
}

#[derive(Default)]
struct State {
    devices: Vec<WpDrmLeaseDeviceV1>,
    device_done: Vec<bool>,
    conns: Vec<ConnData>,
    lease_fd: Option<OwnedFd>,
    finished: bool,
}

pub struct Lease {
    pub fd: OwnedFd,
    pub offer: Offer,
    pub revoked: Arc<AtomicBool>,
    stop_fd: OwnedFd,
    watcher: Option<JoinHandle<()>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let one: u64 = 1;
        unsafe {
            libc::write(self.stop_fd.as_raw_fd(), (&one as *const u64).cast(), 8);
        }
        if let Some(h) = self.watcher.take() {
            let _ = h.join();
        }
    }
}

#[derive(Debug)]
pub struct LeaseError(pub String);
impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lease: {}", self.0)
    }
}
impl std::error::Error for LeaseError {}
fn err<E: std::fmt::Display>(ctx: &str) -> impl FnOnce(E) -> LeaseError + '_ {
    move |e| LeaseError(format!("{ctx}: {e}"))
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = ev {
            if interface == WpDrmLeaseDeviceV1::interface().name {
                let idx = st.devices.len();
                st.devices.push(reg.bind::<WpDrmLeaseDeviceV1, _, _>(name, 1, qh, idx));
                st.device_done.push(false);
            }
        }
    }
}

impl Dispatch<WpDrmLeaseDeviceV1, usize> for State {
    fn event(
        st: &mut Self,
        _: &WpDrmLeaseDeviceV1,
        ev: wp_drm_lease_device_v1::Event,
        dev: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wp_drm_lease_device_v1::Event::Connector { id } => {
                st.conns.push(ConnData { device: *dev, obj: id, info: Offer { device: *dev, ..Default::default() } })
            }
            wp_drm_lease_device_v1::Event::Done => st.device_done[*dev] = true,
            _ => {} // drm_fd: read-only fd for enumeration; we don't need it
        }
    }
    event_created_child!(State, WpDrmLeaseDeviceV1, [
        wp_drm_lease_device_v1::EVT_CONNECTOR_OPCODE => (WpDrmLeaseConnectorV1, ()),
    ]);
}

impl Dispatch<WpDrmLeaseConnectorV1, ()> for State {
    fn event(
        st: &mut Self,
        obj: &WpDrmLeaseConnectorV1,
        ev: wp_drm_lease_connector_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(c) = st.conns.iter_mut().find(|c| &c.obj == obj) else { return };
        match ev {
            wp_drm_lease_connector_v1::Event::Name { name } => c.info.name = name,
            wp_drm_lease_connector_v1::Event::Description { description } => c.info.description = description,
            wp_drm_lease_connector_v1::Event::ConnectorId { connector_id } => c.info.connector_id = connector_id,
            wp_drm_lease_connector_v1::Event::Withdrawn => c.info.withdrawn = true,
            _ => {}
        }
    }
}

impl Dispatch<WpDrmLeaseRequestV1, ()> for State {
    fn event(_: &mut Self, _: &WpDrmLeaseRequestV1, _: <WpDrmLeaseRequestV1 as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WpDrmLeaseV1, ()> for State {
    fn event(st: &mut Self, _: &WpDrmLeaseV1, ev: wp_drm_lease_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            wp_drm_lease_v1::Event::LeaseFd { leased_fd } => st.lease_fd = Some(leased_fd),
            wp_drm_lease_v1::Event::Finished => st.finished = true,
            _ => {}
        }
    }
}

fn discover() -> Result<(Connection, EventQueue<State>, State), LeaseError> {
    let conn = Connection::connect_to_env().map_err(err("connect to Wayland (WAYLAND_DISPLAY set?)"))?;
    let mut q = conn.new_event_queue();
    let qh = q.handle();
    conn.display().get_registry(&qh, ());
    let mut st = State::default();
    q.roundtrip(&mut st).map_err(err("registry"))?;
    if st.devices.is_empty() {
        return Err(LeaseError("compositor offers no wp_drm_lease_device_v1".into()));
    }
    // drm_fd + connectors + done arrive after bind; a couple of roundtrips collects them.
    for _ in 0..4 {
        q.roundtrip(&mut st).map_err(err("roundtrip"))?;
        if st.device_done.iter().all(|d| *d) {
            break;
        }
    }
    Ok((conn, q, st))
}

/// Connectors currently offered for lease.
pub fn offers() -> Result<Vec<Offer>, LeaseError> {
    let (_c, _q, st) = discover()?;
    Ok(st.conns.iter().filter(|c| !c.info.withdrawn).map(|c| c.info.clone()).collect())
}

/// The connected connector whose EDID names XREAL, from sysfs: (card, connector), e.g. ("card1", "DP-2").
pub fn xreal_connector() -> Option<(String, String)> {
    let mut found: Vec<(String, String)> = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let (card, conn) = name.split_once('-')?;
            if !card.starts_with("card") {
                return None;
            }
            let status = std::fs::read_to_string(e.path().join("status")).ok()?;
            let edid = std::fs::read(e.path().join("edid")).ok()?;
            (status.trim() == "connected" && crate::edid::names_xreal(&edid)).then(|| (card.to_string(), conn.to_string()))
        })
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Is this offer the glasses? Its description names XREAL, or it is the connector whose EDID does.
pub fn is_glasses(o: &Offer, sysfs_connector: Option<&str>) -> bool {
    !o.withdrawn && (o.description.to_ascii_uppercase().contains("XREAL") || sysfs_connector.is_some_and(|c| c == o.name))
}

/// The glasses, if the compositor offers them for lease. `Err` only says why there's no answer
/// (no Wayland, no lease protocol); `Ok(None)`: the compositor leases nothing that is the glasses.
pub fn glasses_offer() -> Result<Option<Offer>, LeaseError> {
    let conn = xreal_connector().map(|(_, c)| c);
    Ok(offers()?.into_iter().find(|o| is_glasses(o, conn.as_deref())))
}

/// Lease the connector whose name equals `want` (e.g. "DP-8"), or whose description
/// contains "XREAL" if `want` is None.
pub fn acquire(want: Option<&str>) -> Result<Lease, LeaseError> {
    let (conn, mut q, mut st) = discover()?;
    let qh = q.handle();
    let sysfs_conn = want.is_none().then(|| xreal_connector().map(|(_, n)| n)).flatten();
    let pick = st
        .conns
        .iter()
        .filter(|c| !c.info.withdrawn)
        .find(|c| match want {
            Some(n) => c.info.name == n,
            None => is_glasses(&c.info, sysfs_conn.as_deref()),
        })
        .map(|c| (c.device, c.obj.clone(), c.info.clone()));
    let Some((dev, obj, offer)) = pick else {
        let list: Vec<String> =
            st.conns.iter().map(|c| format!("{} ({})", c.info.name, c.info.description)).collect();
        return Err(LeaseError(format!(
            "connector {:?} not offered; offered: {:?}. Is the EDID override applied (scripts/edid-override.sh)?",
            want.unwrap_or("XREAL*"),
            list
        )));
    };
    let req = st.devices[dev].create_lease_request(&qh, ());
    req.request_connector(&obj);
    let lease = req.submit(&qh, ());
    while st.lease_fd.is_none() && !st.finished {
        q.blocking_dispatch(&mut st).map_err(err("dispatch"))?;
    }
    let Some(fd) = st.lease_fd.take() else {
        return Err(LeaseError(format!("compositor refused the lease for {}", offer.name)));
    };

    // Watch for revocation for as long as `Lease` is held; stop_fd wakes it cleanly on Drop.
    let raw_efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw_efd < 0 {
        return Err(LeaseError(format!("eventfd: {}", std::io::Error::last_os_error())));
    }
    let stop_fd = unsafe { OwnedFd::from_raw_fd(raw_efd) };
    let watch_stop = stop_fd.try_clone().map_err(err("clone eventfd"))?;
    let revoked = Arc::new(AtomicBool::new(false));
    let rv = revoked.clone();
    let watcher = std::thread::Builder::new()
        .name("xr-lease".into())
        .spawn(move || {
            let wl_fd = conn.as_fd().as_raw_fd();
            let s_fd = watch_stop.as_raw_fd();
            let mut stopped = false;
            while !st.finished && !stopped {
                let _ = q.dispatch_pending(&mut st);
                if st.finished {
                    break;
                }
                let _ = conn.flush();
                if let Some(guard) = q.prepare_read() {
                    let mut pfds = [
                        libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 },
                        libc::pollfd { fd: s_fd, events: libc::POLLIN, revents: 0 },
                    ];
                    let r = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                    if r < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if pfds[1].revents != 0 {
                        stopped = true;
                        drop(guard);
                        break;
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
            lease.destroy();
            let _ = conn.flush();
            if !stopped {
                rv.store(true, Release);
                eprintln!("xr-lease: lease ended by compositor");
            }
        })
        .map_err(err("spawn"))?;
    Ok(Lease { fd, offer, revoked, stop_fd, watcher: Some(watcher) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(name: &str, description: &str) -> Offer {
        Offer { name: name.into(), description: description.into(), connector_id: 90, ..Default::default() }
    }

    #[test]
    fn glasses_by_description_or_connector() {
        assert!(is_glasses(&offer("DP-2", "XREAL 1S (DP-2)"), None));
        assert!(is_glasses(&offer("DP-2", "Unknown"), Some("DP-2")));
        assert!(!is_glasses(&offer("DP-3", "Unknown"), Some("DP-2")));
        assert!(!is_glasses(&offer("DP-3", "Valve Index"), None));
        let mut w = offer("DP-2", "XREAL 1S");
        w.withdrawn = true;
        assert!(!is_glasses(&w, Some("DP-2")));
    }
}
