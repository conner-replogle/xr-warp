//! Atomic KMS on a leased (or master) DRM fd.
//!
//! Setup uses the `drm` crate (enumeration, property lookup, FB creation). The per-frame
//! path does NOT: `drm::control::Device::atomic_commit` and `receive_events` allocate,
//! so `flip()` calls the raw ioctl through `drm-ffi` with preallocated arrays and
//! `read_events()` parses `drm_event_vblank` records from a fixed buffer.
//!
//! Flip timestamps are CLOCK_MONOTONIC (checked at open via DRM_CAP_TIMESTAMP_MONOTONIC),
//! the same clock as `main::monotonic_ns`.
//!
//! The first flip event after the initial modeset carries timestamp 0 (the CRTC wasn't running
//! yet): it still completes the flip, but its time isn't a vblank (`FlipEvent::has_time`).

use drm::control::{self, connector, crtc, framebuffer, plane, property, Device as ControlDevice, Mode, ModeTypeFlags};
use drm::{ClientCapability, Device as DrmDevice, DriverCapability};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

pub struct Card(pub OwnedFd);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl DrmDevice for Card {}
impl ControlDevice for Card {}

fn ioerr(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

#[derive(Debug, Clone, Copy)]
pub struct ModeTiming {
    pub hdisplay: u32,
    pub vdisplay: u32,
    pub htotal: u32,
    pub vtotal: u32,
    pub clock_khz: u32,
}

impl ModeTiming {
    pub fn of(m: &Mode) -> Self {
        let (hd, vd) = m.size();
        Self {
            hdisplay: hd as u32,
            vdisplay: vd as u32,
            htotal: m.hsync().2 as u32,
            vtotal: m.vsync().2 as u32,
            clock_khz: m.clock(),
        }
    }
    /// Exact refresh period from the pixel clock, ns.
    pub fn period_ns(&self) -> u64 {
        (self.htotal as u64 * self.vtotal as u64 * 1_000_000) / self.clock_khz.max(1) as u64
    }
    #[allow(dead_code)]
    /// Duration of vertical blanking, ns — the flip latch window before active scanout.
    pub fn vblank_ns(&self) -> u64 {
        self.period_ns() * self.vtotal.saturating_sub(self.vdisplay) as u64 / self.vtotal.max(1) as u64
    }
    pub fn refresh_hz(&self) -> f64 {
        1e9 / self.period_ns() as f64
    }
}

/// The mode `w`x`h` at `hz` (refresh from the pixel clock, rounded), preferred one first.
pub fn find_mode(modes: &[Mode], w: u32, h: u32, hz: u32) -> Option<Mode> {
    let fits = |m: &&Mode| {
        let t = ModeTiming::of(m);
        t.hdisplay == w && t.vdisplay == h && (t.refresh_hz().round() as u32) == hz
    };
    modes
        .iter()
        .filter(fits)
        .max_by_key(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        .copied()
}

/// Mode choice: the highest refresh at the native (largest) size, which minimizes
/// scanout latency. `want` = (w, h, hz) overrides when present in the list.
pub fn pick_mode(modes: &[Mode], want: Option<(u32, u32, u32)>) -> Option<Mode> {
    if let Some((w, h, hz)) = want {
        if let Some(m) = find_mode(modes, w, h, hz) {
            return Some(m);
        }
    }
    let area = |m: &Mode| {
        let (w, h) = m.size();
        w as u32 * h as u32
    };
    let max_area = modes.iter().map(area).max()?;
    modes
        .iter()
        .filter(|m| area(m) == max_area)
        .max_by(|a, b| {
            ModeTiming::of(a)
                .refresh_hz()
                .total_cmp(&ModeTiming::of(b).refresh_hz())
                .then(a.mode_type().contains(ModeTypeFlags::PREFERRED).cmp(&b.mode_type().contains(ModeTypeFlags::PREFERRED)))
        })
        .copied()
}

struct Props {
    conn_crtc_id: property::Handle,
    crtc_mode_id: property::Handle,
    crtc_active: property::Handle,
    plane: [property::Handle; 10], // FB_ID CRTC_ID SRC_X SRC_Y SRC_W SRC_H CRTC_X CRTC_Y CRTC_W CRTC_H
    plane_in_fence: Option<property::Handle>,
}

fn prop_handles<T: control::ResourceHandle>(card: &Card, h: T) -> io::Result<Vec<(String, property::Handle)>> {
    let set = card.get_properties(h)?;
    let (hs, _) = set.as_props_and_values();
    hs.iter()
        .map(|p| Ok((card.get_property(*p)?.name().to_string_lossy().into_owned(), *p)))
        .collect()
}

fn find(list: &[(String, property::Handle)], name: &str) -> io::Result<property::Handle> {
    list.iter().find(|(n, _)| n == name).map(|(_, h)| *h).ok_or_else(|| ioerr(format!("missing property {name}")))
}

/// One raw page-flip completion.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct FlipEvent {
    pub vblank_ns: u64,
    pub sequence: u32,
    pub user_data: u64,
    pub crtc_id: u32,
}

impl FlipEvent {
    /// False for the first flip after a modeset (timestamp 0): a completion, but no vblank time.
    pub fn has_time(&self) -> bool {
        self.vblank_ns != 0
    }
}

pub struct Kms {
    pub card: Card,
    pub connector: connector::Handle,
    pub crtc: crtc::Handle,
    pub plane: plane::Handle,
    pub timing: ModeTiming,
    pub connector_name: String,
    mode_blob: Option<property::Value<'static>>,
    props: Props,
    // Preallocated atomic request arrays for the flip path.
    objs: [u32; 1],
    counts: [u32; 1],
    pids: [u32; 2],
    vals: [u64; 2],
    evbuf: [u8; 4096],
}

impl Kms {
    /// Take the first connected connector on `fd` (a lease contains exactly one). With `want_mode`
    /// = (w, h, hz) that mode is required (an error lists what the connector offers instead).
    pub fn open(fd: OwnedFd, want_mode: Option<(u32, u32, u32)>) -> io::Result<Self> {
        let card = Card(fd);
        card.set_client_capability(ClientCapability::UniversalPlanes, true)?;
        card.set_client_capability(ClientCapability::Atomic, true)
            .map_err(|e| ioerr(format!("atomic KMS unavailable: {e}")))?;
        if card.get_driver_capability(DriverCapability::MonotonicTimestamp).unwrap_or(0) != 1 {
            return Err(ioerr("driver flip timestamps are not CLOCK_MONOTONIC"));
        }
        let res = card.resource_handles()?;
        let (conn, info) = res
            .connectors()
            .iter()
            .filter_map(|c| card.get_connector(*c, true).ok().map(|i| (*c, i)))
            .find(|(_, i)| i.state() == connector::State::Connected)
            .ok_or_else(|| ioerr("no connected connector on this fd"))?;
        let connector_name = format!("{}-{}", info.interface().as_str(), info.interface_id());
        let mode = match want_mode {
            Some((w, h, hz)) => find_mode(info.modes(), w, h, hz).ok_or_else(|| {
                let have: Vec<String> = info
                    .modes()
                    .iter()
                    .map(|m| {
                        let t = ModeTiming::of(m);
                        format!("{}x{}@{:.2}", t.hdisplay, t.vdisplay, t.refresh_hz())
                    })
                    .collect();
                ioerr(format!("{connector_name} has no {w}x{h}@{hz} mode (it offers {})", have.join(", ")))
            })?,
            None => pick_mode(info.modes(), None).ok_or_else(|| ioerr("connector has no modes"))?,
        };

        // CRTC: prefer one reachable from the connector's encoders.
        let mut crtcs: Vec<crtc::Handle> = Vec::new();
        for e in info.encoders() {
            if let Ok(ei) = card.get_encoder(*e) {
                crtcs.extend(res.filter_crtcs(ei.possible_crtcs()));
            }
        }
        if crtcs.is_empty() {
            crtcs.extend_from_slice(res.crtcs());
        }
        let crtc = *crtcs.first().ok_or_else(|| ioerr("no CRTC available"))?;

        // Primary plane that can drive this CRTC.
        let mut primary = None;
        for p in card.plane_handles()? {
            let pi = card.get_plane(p)?;
            if !res.filter_crtcs(pi.possible_crtcs()).contains(&crtc) {
                continue;
            }
            let props = card.get_properties(p)?;
            let is_primary = props.iter().any(|(h, v)| {
                card.get_property(*h).is_ok_and(|i| i.name().to_bytes() == b"type") && *v == 1 // DRM_PLANE_TYPE_PRIMARY
            });
            if is_primary {
                primary = Some(p);
                break;
            }
        }
        let plane = primary.ok_or_else(|| ioerr("no primary plane for CRTC"))?;

        let cp = prop_handles(&card, conn)?;
        let rp = prop_handles(&card, crtc)?;
        let pp = prop_handles(&card, plane)?;
        let pn = ["FB_ID", "CRTC_ID", "SRC_X", "SRC_Y", "SRC_W", "SRC_H", "CRTC_X", "CRTC_Y", "CRTC_W", "CRTC_H"];
        let mut plane_props = [control::from_u32::<property::Handle>(1).unwrap(); 10];
        for (i, n) in pn.iter().enumerate() {
            plane_props[i] = find(&pp, n)?;
        }
        let props = Props {
            conn_crtc_id: find(&cp, "CRTC_ID")?,
            crtc_mode_id: find(&rp, "MODE_ID")?,
            crtc_active: find(&rp, "ACTIVE")?,
            plane: plane_props,
            plane_in_fence: find(&pp, "IN_FENCE_FD").ok(),
        };
        let mode_blob = Some(card.create_property_blob(&mode)?);
        Ok(Self {
            card,
            connector: conn,
            crtc,
            plane,
            timing: ModeTiming::of(&mode),
            connector_name,
            mode_blob,
            props,
            objs: [0],
            counts: [0],
            pids: [0; 2],
            vals: [0; 2],
            evbuf: [0; 4096],
        })
    }

    #[allow(dead_code)]
    pub fn has_in_fence(&self) -> bool {
        self.props.plane_in_fence.is_some()
    }

    /// Whether the leased connector is still physically connected. Reads the kernel's cached
    /// hotplug status without forcing a DDC/EDID probe, and allocates nothing.
    pub fn connector_connected(&self) -> bool {
        loop {
            match drm_ffi::mode::get_connector(self.card.as_fd(), self.connector.into(), None, None, None, None, false) {
                Ok(info) => return connector::State::from(info.connection) == connector::State::Connected,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }

    /// Turn the output off (plane, CRTC and connector unbound). Blocking; best effort on the way out,
    /// so the glasses go dark rather than freezing on the last frame.
    pub fn disable(&self) -> io::Result<()> {
        use control::atomic::AtomicModeReq;
        use control::property::Value;
        let mut req = AtomicModeReq::new();
        let p = &self.props.plane;
        req.add_property(self.plane, p[0], Value::Framebuffer(None));
        req.add_property(self.plane, p[1], Value::CRTC(None));
        req.add_property(self.connector, self.props.conn_crtc_id, Value::CRTC(None));
        req.add_property(self.crtc, self.props.crtc_active, Value::Boolean(false));
        req.add_property(self.crtc, self.props.crtc_mode_id, Value::Unknown(0));
        self.card.atomic_commit(control::AtomicCommitFlags::ALLOW_MODESET, req)
    }

    /// Full modeset showing `fb`. Blocking; requests a flip event so timing starts at once.
    pub fn modeset(&self, fb: framebuffer::Handle) -> io::Result<()> {
        use control::atomic::AtomicModeReq;
        use control::property::Value;
        let blob = self.mode_blob.ok_or_else(|| ioerr("missing mode property blob"))?;
        let (w, h) = (self.timing.hdisplay as u64, self.timing.vdisplay as u64);
        let mut req = AtomicModeReq::new();
        req.add_property(self.connector, self.props.conn_crtc_id, Value::CRTC(Some(self.crtc)));
        req.add_property(self.crtc, self.props.crtc_mode_id, blob);
        req.add_property(self.crtc, self.props.crtc_active, Value::Boolean(true));
        let p = &self.props.plane;
        req.add_property(self.plane, p[0], Value::Framebuffer(Some(fb)));
        req.add_property(self.plane, p[1], Value::CRTC(Some(self.crtc)));
        req.add_property(self.plane, p[2], Value::UnsignedRange(0));
        req.add_property(self.plane, p[3], Value::UnsignedRange(0));
        req.add_property(self.plane, p[4], Value::UnsignedRange(w << 16));
        req.add_property(self.plane, p[5], Value::UnsignedRange(h << 16));
        req.add_property(self.plane, p[6], Value::SignedRange(0));
        req.add_property(self.plane, p[7], Value::SignedRange(0));
        req.add_property(self.plane, p[8], Value::UnsignedRange(w));
        req.add_property(self.plane, p[9], Value::UnsignedRange(h));
        self.card.atomic_commit(
            control::AtomicCommitFlags::ALLOW_MODESET | control::AtomicCommitFlags::PAGE_FLIP_EVENT,
            req,
        )
    }

    /// Non-blocking page flip to `fb`, optionally gated on a GPU fence (sync_file fd;
    /// the kernel takes its own reference, the caller keeps/closes theirs).
    /// Allocation-free. Returns EBUSY if the previous flip hasn't completed.
    #[inline]
    pub fn flip(&mut self, fb: framebuffer::Handle, in_fence: Option<RawFd>, user_data: u64) -> io::Result<()> {
        let fb_id: u32 = fb.into();
        self.objs[0] = self.plane.into();
        self.pids[0] = self.props.plane[0].into();
        self.vals[0] = fb_id as u64;
        let n = match (in_fence, self.props.plane_in_fence) {
            (Some(f), Some(p)) => {
                self.pids[1] = p.into();
                self.vals[1] = f as u64;
                2
            }
            _ => 1,
        };
        self.counts[0] = n as u32;
        let flags = drm_ffi::drm_sys::DRM_MODE_ATOMIC_NONBLOCK | drm_ffi::drm_sys::DRM_MODE_PAGE_FLIP_EVENT;
        // user_data rides in the drm_mode_atomic struct; drm-ffi's wrapper sets it to 0,
        // so we issue the ioctl ourselves to carry the frame id through to the event.
        let mut a = drm_ffi::drm_sys::drm_mode_atomic {
            flags,
            count_objs: 1,
            objs_ptr: self.objs.as_mut_ptr() as u64,
            count_props_ptr: self.counts.as_mut_ptr() as u64,
            props_ptr: self.pids.as_mut_ptr() as u64,
            prop_values_ptr: self.vals.as_mut_ptr() as u64,
            reserved: 0,
            user_data,
        };
        const DRM_IOCTL_MODE_ATOMIC: libc::c_ulong = 0xc038_64bc; // _IOWR('d', 0xBC, drm_mode_atomic)
        loop {
            // SAFETY: valid fd; `a` points at live, correctly sized arrays for the call.
            let r = unsafe { libc::ioctl(self.card.0.as_raw_fd(), DRM_IOCTL_MODE_ATOMIC, &mut a) };
            if r == 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// Wait up to `timeout_ms` for DRM events and return flip completions via `f`.
    /// Allocation-free. Returns the number of flip events handled.
    pub fn read_events(&mut self, timeout_ms: i32, mut f: impl FnMut(FlipEvent)) -> io::Result<usize> {
        let fd = self.card.0.as_raw_fd();
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(0) } else { Err(e) };
        }
        if r == 0 {
            return Ok(0);
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(ioerr("DRM fd closed or in error"));
        }
        // SAFETY: reading into our own buffer.
        let n = unsafe { libc::read(fd, self.evbuf.as_mut_ptr() as *mut _, self.evbuf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                Ok(0)
            } else {
                Err(e)
            };
        }
        if n == 0 {
            return Err(ioerr("DRM fd EOF"));
        }
        Ok(parse_events(&self.evbuf[..n as usize], &mut f))
    }
}

impl Drop for Kms {
    fn drop(&mut self) {
        if let Some(property::Value::Blob(id)) = self.mode_blob.take() {
            let _ = self.card.destroy_property_blob(id);
        }
    }
}

/// Parse a buffer of `struct drm_event` records; call `f` for each flip completion.
pub fn parse_events(buf: &[u8], f: &mut impl FnMut(FlipEvent)) -> usize {
    const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;
    let rd32 = |o: usize| u32::from_ne_bytes(buf[o..o + 4].try_into().unwrap());
    let mut off = 0;
    let mut n = 0;
    while off + 8 <= buf.len() {
        let (ty, len) = (rd32(off), rd32(off + 4) as usize);
        if len < 8 || off + len > buf.len() {
            break;
        }
        // drm_event_vblank: base(8) user_data(8) tv_sec(4) tv_usec(4) sequence(4) crtc_id(4)
        if ty == DRM_EVENT_FLIP_COMPLETE && len >= 32 {
            let user_data = u64::from_ne_bytes(buf[off + 8..off + 16].try_into().unwrap());
            let sec = rd32(off + 16) as u64;
            let usec = rd32(off + 20) as u64;
            f(FlipEvent {
                vblank_ns: sec * 1_000_000_000 + usec * 1_000,
                sequence: rd32(off + 24),
                user_data,
                crtc_id: rd32(off + 28),
            });
            n += 1;
        }
        off += len;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_ioctl_number() {
        // _IOWR('d', 0xBC, struct drm_mode_atomic)
        let size = std::mem::size_of::<drm_ffi::drm_sys::drm_mode_atomic>() as u64;
        let nr = (3u64 << 30) | (size << 16) | ((b'd' as u64) << 8) | 0xBC;
        assert_eq!(size, 56);
        assert_eq!(nr, 0xc038_64bc);
    }

    #[test]
    fn parses_flip_events() {
        let mut buf = Vec::new();
        for (i, ty) in [(0u32, 0x02u32), (1, 0x01), (2, 0x02)] {
            buf.extend_from_slice(&ty.to_ne_bytes());
            buf.extend_from_slice(&32u32.to_ne_bytes());
            buf.extend_from_slice(&(100 + i as u64).to_ne_bytes());
            buf.extend_from_slice(&(5u32 + i).to_ne_bytes()); // sec
            buf.extend_from_slice(&250_000u32.to_ne_bytes()); // usec
            buf.extend_from_slice(&(7u32 + i).to_ne_bytes());
            buf.extend_from_slice(&42u32.to_ne_bytes());
        }
        let mut got = Vec::new();
        let n = parse_events(&buf, &mut |e| got.push(e));
        assert_eq!(n, 2);
        assert_eq!(got[0].user_data, 100);
        assert_eq!(got[0].vblank_ns, 5_250_000_000);
        assert_eq!(got[1].sequence, 9);
        assert_eq!(got[1].crtc_id, 42);
    }

    fn mode(w: u16, h: u16, htotal: u16, vtotal: u16, clock_khz: u32, preferred: bool) -> Mode {
        let mut m = drm_ffi::drm_mode_modeinfo {
            clock: clock_khz,
            hdisplay: w,
            hsync_start: w + 48,
            hsync_end: w + 80,
            htotal,
            vdisplay: h,
            vsync_start: h + 3,
            vsync_end: h + 9,
            vtotal,
            ..Default::default()
        };
        m.type_ = drm_ffi::DRM_MODE_TYPE_DRIVER | if preferred { drm_ffi::DRM_MODE_TYPE_PREFERRED } else { 0 };
        Mode::from(m)
    }

    /// The 1S's 16:10 modes (its EDID's three detailed timings) plus 1080p ones.
    fn xreal_modes() -> Vec<Mode> {
        vec![
            mode(1920, 1200, 2080, 1242, 232_500, true), // 90 Hz, preferred
            mode(1920, 1200, 2080, 1242, 155_000, false), // 60 Hz
            mode(1920, 1200, 2080, 1242, 310_000, false), // 120 Hz
            mode(1920, 1080, 2200, 1125, 148_500, false), // 60 Hz
        ]
    }

    #[test]
    fn mode_pick() {
        let modes = xreal_modes();
        let m = find_mode(&modes, 1920, 1200, 60).unwrap();
        assert_eq!(m.clock(), 155_000);
        assert_eq!(find_mode(&modes, 1920, 1200, 72), None);
        assert_eq!(find_mode(&modes, 1920, 1080, 60).unwrap().clock(), 148_500);
        // Without a wish: the largest size at the highest refresh.
        assert_eq!(pick_mode(&modes, None).unwrap().clock(), 310_000);
        // A wish that's missing falls back to that.
        assert_eq!(pick_mode(&modes, Some((1920, 1200, 72))).unwrap().clock(), 310_000);
        assert_eq!(pick_mode(&modes, Some((1920, 1200, 60))).unwrap().clock(), 155_000);
        assert_eq!(pick_mode(&[], None), None);
    }

    #[test]
    fn first_flip_after_modeset_has_no_time() {
        let mut buf = Vec::new();
        for sec in [0u32, 7] {
            buf.extend_from_slice(&0x02u32.to_ne_bytes());
            buf.extend_from_slice(&32u32.to_ne_bytes());
            buf.extend_from_slice(&1u64.to_ne_bytes());
            buf.extend_from_slice(&sec.to_ne_bytes());
            buf.extend_from_slice(&0u32.to_ne_bytes());
            buf.extend_from_slice(&0u32.to_ne_bytes());
            buf.extend_from_slice(&42u32.to_ne_bytes());
        }
        let mut got = Vec::new();
        assert_eq!(parse_events(&buf, &mut |e| got.push(e)), 2);
        assert!(!got[0].has_time());
        assert!(got[1].has_time());
    }

    #[test]
    fn truncated_event_buffer_stops() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&0x02u32.to_ne_bytes());
        buf.extend_from_slice(&32u32.to_ne_bytes());
        buf.extend_from_slice(&[0u8; 10]); // short
        assert_eq!(parse_events(&buf, &mut |_| panic!("no event")), 0);
    }

    #[test]
    fn xreal_60hz_timing() {
        // 1920x1200 @ 60 Hz from the 1S EDID: 155.000 MHz, htotal 2080, vtotal 1242
        let t = ModeTiming { hdisplay: 1920, vdisplay: 1200, htotal: 2080, vtotal: 1242, clock_khz: 155_000 };
        assert!((t.refresh_hz() - 60.0).abs() < 1e-3);
        assert_eq!(t.period_ns(), 16_666_838);
    }

    #[test]
    fn xreal_mode_timing() {
        // 1920x1200 @ ~120 Hz from the 1S EDID: 310.000 MHz, htotal 2080, vtotal 1242
        let t = ModeTiming { hdisplay: 1920, vdisplay: 1200, htotal: 2080, vtotal: 1242, clock_khz: 310_000 };
        assert!((t.refresh_hz() - 119.9988).abs() < 1e-3);
        assert_eq!(t.period_ns(), 8_333_419);
        assert!((t.vblank_ns() as i64 - 281_810).abs() < 100);
    }
}
