//! The mouse, ours: one cursor that always lives in the space.
//!
//! The mouse stays Hyprland's device; our Hyprland plugin (`hypr-plugin`, `capture on`) hands its
//! motion, buttons and wheel to us instead of moving Hyprland's cursor, and does what we answer.
//! The cursor is a direction (yaw, pitch) and moves through the space at the speed of whatever it
//! is over: a screen's own points on a screen, the space's scale in the gaps between. It never
//! jumps a gap and never hands over to anything.
//!
//! Over a screen, Hyprland's cursor is warped to the exact spot on that screen's output and
//! buttons and the wheel go back to Hyprland (`click`, `scroll`), so apps, binds and window drags
//! work as always and the cursor is the system's own (the capture shows it). Over a window in the
//! space, the pointer goes to that window through the plugin. Elsewhere (the gaps, our handles and
//! toolbar, or while the desk holds the mouse) Hyprland's cursor is parked out of sight and the
//! desk gets the buttons; the renderer draws the same arrow there.
//!
//! A button pressed on a screen and held (a text selection, a window dragged) stays with Hyprland
//! until it is let go: off the screen's edge Hyprland's cursor waits at that edge.
//!
//! If the desk stops answering we stop telling the plugin we're here, and after 1.5 s it gives the
//! mouse back to Hyprland untouched; so does the end of this process (the socket closes).

use crate::hypr::Brief;
use crate::space::{self, Item, Kind, Space, Surface};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MOD_SHIFT: u32 = 1;
pub const MOD_CTRL: u32 = 4;
pub const MOD_ALT: u32 = 8;
pub const MOD_SUPER: u32 = 64;

/// What the desk hears.
#[derive(Clone, Debug)]
pub enum MEv {
    /// The cursor moved to (yaw, pitch); `parked`: not on a screen (ours to draw); `window`: on a
    /// window in the space (ours to draw, its input through the plugin).
    Motion { at: (f64, f64), parked: bool, window: bool },
    /// `ours`: for the desk (else it went to Hyprland, told for what it means: a drag held).
    Button { button: u32, pressed: bool, ours: bool },
    /// Wheel notches (positive: down), for the desk.
    Wheel(f64),
    Mods(u32),
}

/// A place in the space where the mouse is the desk's (a handle, the toolbar, a menu).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zone {
    pub centre: (f64, f64),
    pub half: (f64, f64),
}

impl Zone {
    #[inline]
    fn contains(&self, (y, p): (f64, f64)) -> bool {
        space::wrap(y - self.centre.0).abs() <= self.half.0 && (p - self.centre.1).abs() <= self.half.1
    }
}

/// What the desk tells the mouse when the layout/zones/mode changes (cached surfaces for 1000 Hz hit checks).
#[derive(Clone, Default)]
pub struct Layout {
    pub space: Space,
    /// Precomputed surface per item in `space.items` (avoids 1000 Hz trig/DQuat rebuilds).
    surfaces: Vec<Option<Surface>>,
    /// Hyprland's outputs (layout points).
    pub monitors: Arc<Vec<Brief>>,
    pub zones: Vec<Zone>,
    /// The desk holds the mouse (an item dragged, a menu open, a tool on): never Hyprland's.
    pub own: bool,
    /// Where Hyprland's cursor goes when it's not on a screen: an output and a point on it.
    pub park: Option<(String, i32, i32)>,
}

impl Layout {
    pub fn build(space: Space, monitors: Arc<Vec<Brief>>, zones: Vec<Zone>, own: bool, park: Option<(String, i32, i32)>) -> Layout {
        let surfaces = space.items.iter().map(|it| usable(it).then(|| it.surface())).collect();
        Layout { space, surfaces, monitors, zones, own, park }
    }
}

struct Shared {
    layout: Arc<Layout>,
    /// Put the cursor here (the desk's: a resync, "where you look").
    warp: Option<(f64, f64)>,
    /// Where Hyprland's cursor was last put (layout points), and when the mouse last moved.
    last_put: Option<(f64, f64)>,
    moved_at: Option<Instant>,
}

pub struct Mouse {
    pub rx: Receiver<MEv>,
    shared: Arc<Mutex<Shared>>,
    beat: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    born: Instant,
    sim: Mutex<Option<Sender<Raw>>>,
}

impl Mouse {
    /// The desk's layout for the next events (also refreshes heartbeat).
    pub fn set_layout(&self, l: Layout) {
        self.shared.lock().unwrap().layout = Arc::new(l);
        self.beat();
    }
    /// Refreshes the desk-alive heartbeat without touching the layout mutex.
    pub fn beat(&self) {
        self.beat.store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    /// The cursor to (yaw, pitch).
    pub fn warp(&self, at: (f64, f64)) {
        self.shared.lock().unwrap().warp = Some(at);
    }
    /// Where Hyprland's cursor was last put, and how long the mouse has been still.
    pub fn last_put(&self) -> (Option<(f64, f64)>, Duration) {
        let s = self.shared.lock().unwrap();
        (s.last_put, s.moved_at.map(|t| t.elapsed()).unwrap_or(Duration::MAX))
    }
    /// A scripted event (simulation only): into Hyprland as a real mouse's would come (`fake`).
    pub fn inject(&self, r: Raw) -> bool {
        self.sim.lock().unwrap().as_ref().is_some_and(|t| t.send(r).is_ok())
    }
}

impl Drop for Mouse {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The mouse through the plugin. Fails (and the desk goes on the old way) when the plugin isn't
/// loaded or too old.
pub fn start() -> Result<Mouse> {
    start_with(false)
}

/// The same, and scripted events too (`inject`): for the simulation.
pub fn start_sim() -> Result<Mouse> {
    start_with(true)
}

fn start_with(sim: bool) -> Result<Mouse> {
    let (tx, rx) = channel();
    let shared = Arc::new(Mutex::new(Shared {
        layout: Arc::new(Layout::default()),
        warp: None,
        last_put: None,
        moved_at: None,
    }));
    let born = Instant::now();
    // Grace window while renderer/KMS initializes before frame 1.
    let beat = Arc::new(AtomicU64::new(3000));
    let stop = Arc::new(AtomicBool::new(false));
    let plug = Plug::connect()?;
    let (raw_tx, raw_rx) = channel();
    {
        let (shared, beat, stop) = (shared.clone(), beat.clone(), stop.clone());
        std::thread::Builder::new().name("xr.mouse".into()).spawn(move || {
            if let Err(e) = run(plug, tx, shared, beat, stop, born, raw_rx) {
                eprintln!("[mouse] stopped: {e:#}");
            }
        })?;
    }
    Ok(Mouse { rx, shared, beat, stop, born, sim: Mutex::new(sim.then_some(raw_tx)) })
}

// ---- the plugin ----

/// Its protocol, at least (`ping`).
pub const PROTOCOL: u32 = 4;

/// The stream socket to the Hyprland plugin: batched commands out, non-blocking event lines in.
struct Plug {
    sock: UnixStream,
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    down_since: Option<Instant>,
}

impl Plug {
    fn connect() -> Result<Plug> {
        let path = crate::hypr::plugin_socket().context("no Hyprland instance to talk to")?;
        let mut s = UnixStream::connect(&path).with_context(|| format!("the xr-warp Hyprland plugin isn't loaded ({path}): hyprctl plugin load …/hypr-plugin/xrwarp.so"))?;
        s.set_read_timeout(Some(Duration::from_millis(500)))?;
        s.set_write_timeout(Some(Duration::from_millis(100)))?;
        s.write_all(b"ping\n")?;
        let mut line = String::new();
        {
            let mut r = BufReader::new(&s);
            r.read_line(&mut line).context("the plugin didn't answer")?;
        }
        let proto = line.split_whitespace().skip_while(|w| *w != "protocol").nth(1).and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
        if proto < PROTOCOL {
            bail!("the xr-warp Hyprland plugin is too old ({}): rebuild and reload it", line.trim());
        }
        s.write_all(b"capture on\n")?;
        // Non-blocking read after handshake: capture on only answers on error (or starts sending k/m events).
        s.set_nonblocking(true)?;
        Ok(Plug {
            sock: s,
            in_buf: Vec::with_capacity(4096),
            out_buf: Vec::with_capacity(1024),
            down_since: None,
        })
    }

    #[inline]
    fn queue_str(&mut self, line: &str) {
        if self.down_since.is_some() {
            return;
        }
        self.out_buf.extend_from_slice(line.as_bytes());
        self.out_buf.push(b'\n');
    }

    #[inline]
    fn queue_fmt(&mut self, args: std::fmt::Arguments<'_>) {
        if self.down_since.is_some() {
            return;
        }
        let _ = self.out_buf.write_fmt(args);
        self.out_buf.push(b'\n');
    }

    fn flush(&mut self) {
        if self.down_since.is_some() || self.out_buf.is_empty() {
            self.out_buf.clear();
            return;
        }
        let mut off = 0;
        while off < self.out_buf.len() {
            match self.sock.write(&self.out_buf[off..]) {
                Ok(0) => {
                    self.mark_down("lost the plugin");
                    break;
                }
                Ok(n) => off += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    // Brief wait for socket writability (max 100ms).
                    let mut pfd = libc::pollfd { fd: self.sock.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                    let r = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if r <= 0 || pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                        self.mark_down("lost the plugin");
                        break;
                    }
                }
                Err(_) => {
                    self.mark_down("lost the plugin");
                    break;
                }
            }
        }
        self.out_buf.clear();
    }

    fn mark_down(&mut self, why: &str) {
        if self.down_since.is_none() {
            eprintln!("[mouse] {why}: the mouse is Hyprland's until it's back");
            self.down_since = Some(Instant::now());
            self.in_buf.clear();
            self.out_buf.clear();
        }
    }

    /// Reads all available bytes without blocking and appends parsed events to `raws`.
    fn drain_events(&mut self, raws: &mut Vec<Raw>, cur: &mut Cursor, tx: &Sender<MEv>) {
        let mut tmp = [0u8; 4096];
        loop {
            match self.sock.read(&mut tmp) {
                Ok(0) => {
                    self.mark_down("the plugin closed the socket");
                    return;
                }
                Ok(n) => self.in_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.mark_down("the plugin socket failed");
                    return;
                }
            }
        }
        let mut start = 0;
        while let Some(rel) = self.in_buf[start..].iter().position(|&b| b == b'\n') {
            let line = std::str::from_utf8(&self.in_buf[start..start + rel]).unwrap_or("").trim_end_matches('\r');
            start += rel + 1;
            let mut it = line.split_whitespace();
            let next_f = |it: &mut std::str::SplitWhitespace<'_>| it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            match it.next() {
                Some("m") => {
                    let dx = next_f(&mut it);
                    let dy = next_f(&mut it);
                    raws.push(Raw::Motion(dx, dy));
                }
                Some("b") => {
                    let b = next_f(&mut it) as u32;
                    let p = next_f(&mut it) != 0.0;
                    raws.push(Raw::Button(b, p));
                }
                Some("w") => {
                    let h = it.next() == Some("h");
                    let delta = next_f(&mut it);
                    let v120 = next_f(&mut it);
                    let source = next_f(&mut it) as u32;
                    raws.push(Raw::Axis { h, delta, v120, source });
                }
                Some("k") => {
                    let m = next_f(&mut it) as u32 & (MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER);
                    if m != cur.mods {
                        cur.mods = m;
                        let _ = tx.send(MEv::Mods(m));
                    }
                }
                Some(_) => eprintln!("[mouse] plugin: {}", line.trim()),
                None => {}
            }
        }
        if start > 0 {
            self.in_buf.drain(..start);
        }
        if self.in_buf.len() > 65536 {
            self.in_buf.clear();
        }
    }

    /// Back after the plugin was reloaded (or Hyprland restarted it).
    fn again(&mut self) {
        if self.down_since.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            match Plug::connect() {
                Ok(p) => {
                    eprintln!("[mouse] the plugin is back: the mouse is ours again");
                    *self = p;
                }
                Err(_) => self.down_since = Some(Instant::now()),
            }
        }
    }
}

/// The desk not heard from for this long: the mice go back to Hyprland.
const DEAD: u64 = 1500;

struct Cursor {
    at: (f64, f64),
    parked: bool,
    /// Buttons held: for the desk (true) or Hyprland (false, and the item display name they were pressed on).
    held: HashMap<u32, (bool, Option<String>)>,
    parked_at: Instant,
    mods: u32,
    /// The space window under the cursor (its address): its input goes through the plugin.
    window: Option<String>,
    /// The screen (item display name) Hyprland's cursor was last put on: moving on it goes through
    /// Hyprland's own motion path; onto another, or out of parking, is a jump.
    on_screen: Option<String>,
}

/// A mouse's input, from the plugin or a test script (ctl `mouse …`).
#[derive(Clone, Copy, Debug)]
pub enum Raw {
    /// Accelerated motion, points.
    Motion(f64, f64),
    Button(u32, bool),
    /// Wheel, v120 (vertical, horizontal); positive is down / right (a script's).
    Wheel(f64, f64),
    /// An axis event as Hyprland had it: given back to it unchanged when it's Hyprland's.
    Axis { h: bool, delta: f64, v120: f64, source: u32 },
    /// A modifier key (evdev code).
    Key(u32, bool),
}

/// Our idea of being here, told this often (the plugin gives the mouse back after 1.5 s without).
const BEAT: Duration = Duration::from_millis(250);

fn run(mut plug: Plug, tx: Sender<MEv>, shared: Arc<Mutex<Shared>>, beat: Arc<AtomicU64>, stop: Arc<AtomicBool>, born: Instant, sim: Receiver<Raw>) -> Result<()> {
    let mut cur = Cursor { at: (0.0, 0.0), parked: false, held: HashMap::new(), parked_at: Instant::now(), mods: 0, window: None, on_screen: None };
    let mut holding = true;
    let mut beat_sent = Instant::now();
    let mut raws: Vec<Raw> = Vec::with_capacity(64);
    while !stop.load(Ordering::Relaxed) {
        // The desk alive: we keep saying so; else the plugin lets the mouse go until it is again.
        let alive = born.elapsed().as_millis() as u64 <= beat.load(Ordering::Relaxed) + DEAD;
        if alive != holding {
            holding = alive;
            if alive {
                plug.queue_str("capture on");
            }
            eprintln!("[mouse] {}", if alive { "ours again" } else { "the desk isn't answering: the mouse is Hyprland's until it does" });
        }
        if alive && beat_sent.elapsed() >= BEAT {
            plug.queue_str("beat");
            beat_sent = Instant::now();
        }
        plug.again();
        // This round's input, as raw events: scripted ones go into Hyprland as a mouse's would.
        for r in sim.try_iter() {
            match r {
                Raw::Motion(dx, dy) => plug.queue_fmt(format_args!("fake move {dx} {dy}")),
                Raw::Button(b, p) => plug.queue_fmt(format_args!("fake button {b} {}", p as u8)),
                Raw::Wheel(v, h) => {
                    for (v120, a) in [(v, 'v'), (h, 'h')] {
                        if v120 != 0.0 {
                            plug.queue_fmt(format_args!("fake axis {a} {} {}", v120 / 120.0 * 15.0, v120.round() as i32));
                        }
                    }
                }
                Raw::Key(code, pressed) => key(&mut cur, &tx, code, pressed),
                Raw::Axis { h, delta, v120, source } => {
                    plug.queue_fmt(format_args!("fake axis {} {delta} {} {source}", if h { 'h' } else { 'v' }, v120.round() as i32));
                }
            }
        }
        plug.flush();

        raws.clear();
        if plug.down_since.is_some() {
            std::thread::sleep(Duration::from_millis(20));
        } else {
            let mut pfd = libc::pollfd { fd: plug.sock.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let r = unsafe { libc::poll(&mut pfd, 1, 4) };
            if r > 0 {
                if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    plug.mark_down("the plugin disconnected");
                } else if pfd.revents & libc::POLLIN != 0 {
                    plug.drain_events(&mut raws, &mut cur, &tx);
                }
            }
        }

        // Snapshot layout + warp under a tiny lock; NEVER hold `shared` across plugin socket writes.
        let (layout, warp) = {
            let mut sh = shared.lock().unwrap();
            (sh.layout.clone(), sh.warp.take())
        };
        if let Some(w) = warp {
            cur.at = w;
        }
        if raws.is_empty() {
            continue;
        }
        let mut last_put = None;
        let mut moved = false;
        let mut pending_motion = false;
        let flush_motion = |plug: &mut Plug, cur: &mut Cursor, layout: &Layout, last_put: &mut Option<(f64, f64)>, tx: &Sender<MEv>| {
            if let Some(p) = place(plug, cur, layout) {
                *last_put = Some(p);
            }
            let _ = tx.send(MEv::Motion { at: cur.at, parked: cur.parked, window: cur.window.is_some() });
        };

        for &raw in &raws {
            match raw {
                Raw::Key(code, pressed) => key(&mut cur, &tx, code, pressed),
                _ if !holding => {}
                Raw::Motion(dx, dy) => {
                    moved = true;
                    // On a screen: its own points, as a monitor (and on past its edge along its plane,
                    // so leaving it is smooth). Elsewhere: the space's scale.
                    match on(&layout, cur.at).filter(|_| !layout.own) {
                        Some(h) => {
                            let it = &layout.space.items[h.index];
                            let (u, v) = (h.u + dx / it.rect.w as f64, h.v + dy / it.rect.h as f64);
                            let (y, p) = it.at(u, v);
                            cur.at = (space::wrap(y), p.clamp(-80.0, 80.0));
                        }
                        None => {
                            let k = layout.space.k.max(0.002);
                            cur.at.0 = space::wrap(cur.at.0 + dx * k);
                            cur.at.1 = (cur.at.1 - dy * k).clamp(-80.0, 80.0);
                        }
                    }
                    pending_motion = true;
                }
                Raw::Button(button, pressed) => {
                    if pending_motion {
                        flush_motion(&mut plug, &mut cur, &layout, &mut last_put, &tx);
                        pending_motion = false;
                    }
                    let ours = if pressed {
                        let ours = (cur.parked && cur.window.is_none()) || layout.own || layout.zones.iter().any(|z| z.contains(cur.at));
                        let on_disp = if ours {
                            None
                        } else {
                            on(&layout, cur.at).map(|h| layout.space.items[h.index].display.clone())
                        };
                        cur.held.insert(button, (ours, on_disp));
                        ours
                    } else {
                        cur.held.remove(&button).map(|h| h.0).unwrap_or(true)
                    };
                    if let Some(w) = cur.window.as_deref().filter(|_| !ours) {
                        if pressed {
                            plug.queue_fmt(format_args!("keyboard {w}"));
                        }
                        plug.queue_fmt(format_args!("button {button} {}", pressed as u8));
                    } else if !ours {
                        plug.queue_fmt(format_args!("click {button} {}", pressed as u8));
                    }
                    let _ = tx.send(MEv::Button { button, pressed, ours });
                    // Let go off a screen: Hyprland's cursor parked now.
                    if !pressed && !ours {
                        if let Some(p) = place(&mut plug, &mut cur, &layout) {
                            last_put = Some(p);
                        }
                    }
                }
                // (A script's wheel went into Hyprland as a mouse's and comes back as an Axis.)
                Raw::Wheel(..) => {}
                Raw::Axis { h, delta, v120, source } => {
                    if pending_motion {
                        flush_motion(&mut plug, &mut cur, &layout, &mut last_put, &tx);
                        pending_motion = false;
                    }
                    let ours = (cur.parked && cur.window.is_none()) || layout.own || layout.zones.iter().any(|z| z.contains(cur.at));
                    let a = if h { 'h' } else { 'v' };
                    if !ours && cur.window.is_some() {
                        plug.queue_fmt(format_args!("axis {a} {delta} {}", v120.round() as i32));
                    } else if ours {
                        // Notches (a touchpad's scroll counted as its distance).
                        let n = if v120 != 0.0 { v120 / 120.0 } else { delta / 15.0 };
                        if !h && n != 0.0 {
                            let _ = tx.send(MEv::Wheel(n));
                        }
                    } else {
                        plug.queue_fmt(format_args!("scroll {a} {delta} {} {source}", v120.round() as i32));
                    }
                }
            }
        }
        if pending_motion {
            flush_motion(&mut plug, &mut cur, &layout, &mut last_put, &tx);
        }
        plug.flush();
        if moved || last_put.is_some() {
            let mut sh = shared.lock().unwrap();
            if moved {
                sh.moved_at = Some(Instant::now());
            }
            if let Some(p) = last_put {
                sh.last_put = Some(p);
            }
        }
    }
    plug.queue_str("capture off");
    plug.flush();
    Ok(())
}

/// A modifier key from a script (the plugin tells the real ones itself).
fn key(cur: &mut Cursor, tx: &Sender<MEv>, code: u32, pressed: bool) {
    let bit = match code {
        42 | 54 => MOD_SHIFT,
        29 | 97 => MOD_CTRL,
        56 | 100 => MOD_ALT,
        125 | 126 => MOD_SUPER,
        _ => 0,
    };
    if bit != 0 {
        let m = if pressed { cur.mods | bit } else { cur.mods & !bit };
        if m != cur.mods {
            cur.mods = m;
            let _ = tx.send(MEv::Mods(m));
        }
    }
}

/// Hyprland's cursor where ours is: on the screen under it, at the edge of the one a held button
/// was pressed on, or parked. Where it was put (layout points), if it moved.
fn place(plug: &mut Plug, cur: &mut Cursor, l: &Layout) -> Option<(f64, f64)> {
    let in_zone = l.zones.iter().any(|z| z.contains(cur.at));
    let hit = if l.own || in_zone { None } else { on(l, cur.at) };
    // A button held from a screen: that screen's (matched by stable display name), clamped to its edge off it.
    let held_idx = cur
        .held
        .values()
        .find(|(ours, _)| !ours)
        .and_then(|(_, disp)| disp.as_deref())
        .and_then(|d| l.space.items.iter().position(|it| it.display == d && usable(it)));
    let target = match (held_idx, hit) {
        (Some(i), Some(h)) if h.index != i => Some((h.index, h.u, h.v)),
        (Some(i), _) => {
            let it = &l.space.items[i];
            let dir = space::direction(cur.at.0, cur.at.1);
            let (u, v) = l.surfaces.get(i).and_then(|s| s.as_ref()).and_then(|s| s.hit(dir)).unwrap_or((-9.0, -9.0));
            // A window keeps getting the pointer past its edge (a selection dragged on); a screen
            // has its cursor at its edge.
            if it.kind == Kind::Window {
                Some((i, u.clamp(-2.0, 3.0), v.clamp(-2.0, 3.0)))
            } else {
                Some((i, u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)))
            }
        }
        (None, Some(h)) => Some((h.index, h.u, h.v)),
        (None, None) => None,
    };
    // A window in the space: the pointer to it through the plugin, Hyprland's parked.
    let window = target.and_then(|(i, u, v)| {
        let it = &l.space.items[i];
        (it.kind == Kind::Window && !it.address.is_empty()).then_some((it.address.as_str(), u * it.rect.w as f64, v * it.rect.h as f64))
    });
    match window {
        Some((a, x, y)) => {
            if cur.window.as_deref().is_some_and(|w| w != a) {
                plug.queue_str("leave");
            }
            // The keyboard follows the mouse onto it, as it does on the screens (follow_mouse);
            // not while a button is held (a drag carried over it).
            if cur.window.as_deref() != Some(a) && cur.held.is_empty() {
                plug.queue_fmt(format_args!("keyboard {a}"));
            }
            plug.queue_fmt(format_args!("pointer {a} {x:.2} {y:.2}"));
            if cur.window.as_deref() != Some(a) {
                cur.window = Some(a.to_string());
            }
        }
        None => {
            if cur.window.take().is_some() {
                plug.queue_str("leave");
            }
        }
    }
    match target.filter(|_| window.is_none()) {
        Some((i, u, v)) => {
            let disp = &l.space.items[i].display;
            let along = !cur.parked && cur.on_screen.as_deref() == Some(disp.as_str());
            cur.parked = false;
            if cur.on_screen.as_deref() != Some(disp.as_str()) {
                cur.on_screen = Some(disp.clone());
            }
            let r = l.space.items[i].rect;
            let x = r.x as f64 + (u * r.w as f64).clamp(0.0, r.w as f64 - 0.5);
            let y = r.y as f64 + (v * r.h as f64).clamp(0.0, r.h as f64 - 0.5);
            put(plug, l, x, y, along)
        }
        None => {
            // Parked (once, and again now and then in case something moved it).
            if cur.parked && cur.parked_at.elapsed() < Duration::from_millis(500) {
                return None;
            }
            cur.parked = true;
            cur.parked_at = Instant::now();
            cur.on_screen = None;
            let (name, x, y) = l.park.as_ref()?;
            let m = l.monitors.iter().find(|m| &m.name == name)?;
            let (x, y) = ((m.x + x) as f64, (m.y + y) as f64);
            // Put away: Hyprland's focus doesn't follow it there (the keyboard and new windows stay
            // where you were).
            plug.queue_fmt(format_args!("park {x:.3} {y:.3}"));
            Some((x, y))
        }
    }
}

/// The item the cursor is on: really on it (using precomputed surfaces and one `direction()` call).
fn on(l: &Layout, at: (f64, f64)) -> Option<space::Hit> {
    let dir = space::direction(at.0, at.1);
    l.surfaces.iter().enumerate().rev().find_map(|(index, surf)| {
        let (u, v) = surf.as_ref()?.hit(dir)?;
        ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some(space::Hit { index, corner: None, u, v })
    })
}

fn usable(it: &Item) -> bool {
    it.live() && it.rect.w >= 8 && it.rect.h >= 8
}

/// Hyprland's cursor to layout point (x, y) (on an output, else nowhere): `along` the screen it's on
/// through Hyprland's own motion path (apps get motion as from a mouse: relative motion, frames,
/// Hyprland's drags), else a jump.
fn put(plug: &mut Plug, l: &Layout, x: f64, y: f64, along: bool) -> Option<(f64, f64)> {
    l.monitors.iter().find(|m| x >= m.x as f64 && x < (m.x + m.w) as f64 && y >= m.y as f64 && y < (m.y + m.h) as f64)?;
    plug.queue_fmt(format_args!("{} {x:.3} {y:.3}", if along { "to" } else { "warp" }));
    Some((x, y))
}
