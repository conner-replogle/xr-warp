//! xr-warp: your connected monitors, held still around you in XREAL 1S glasses, on Hyprland.
//!
//! Anchoring and lens correction work as in the Mac app (xreal-spaces): host render. We track the head
//! from the glasses' IMU (Kalman filter with the factory calibration), draw every monitor from that pose
//! into a 1920x1200@60 frame spanning the displays' real angle, stamp the pose into the frame's top two
//! rows, and stream our pose to the glasses ~1000 times a second. The glasses' X1 re-aims each strip to
//! the newest pose just before it lights up and corrects for the lenses.

mod capture;
mod control;
mod hostrender;
mod hypr;
mod imu;
mod menu;
mod netlog;
mod render;
mod tracker;

use anyhow::{bail, Context, Result};
use glam::DQuat;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Brightness 0–9 and tint 0 (lightest)–2: both work in host render, neither can be read back.
const BRIGHTNESS: u16 = 0x271C;
const TINT: u16 = 0x2727;

static RUNNING: AtomicBool = AtomicBool::new(true);
static RECENTER: AtomicBool = AtomicBool::new(false);

/// Seconds on a monotonic clock (shared by the IMU thread and the renderer).
pub fn now_s() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGUSR1 {
        RECENTER.store(true, Ordering::Relaxed);
    } else {
        RUNNING.store(false, Ordering::Relaxed);
    }
}

struct Args {
    center: Option<String>,
    width_deg: f64,
    predict_ms: f64,
    force_host_render: bool,
    preview: Option<String>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args { center: None, width_deg: 40.0, predict_ms: 30.0, force_host_render: false, preview: None };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--center" => a.center = Some(it.next().context("--center NAME")?),
            "--width" => a.width_deg = it.next().context("--width DEGREES")?.parse()?,
            "--predict-ms" => a.predict_ms = it.next().context("--predict-ms MS")?.parse()?,
            "--force-host-render" => a.force_host_render = true,
            "--preview" => a.preview = Some(it.next().context("--preview OUTPUT")?),
            "--recenter" => {
                // Tell a running xr-warp to recenter (for a Hyprland key binding).
                let st = std::process::Command::new("pkill").args(["-USR1", "-x", "xr-warp"]).status()?;
                std::process::exit(if st.success() { 0 } else { 1 });
            }
            "-h" | "--help" => {
                println!(
                    "xr-warp: your monitors around you in XREAL 1S glasses (host render)\n\n\
                     --center NAME      the monitor straight ahead (default: the focused one)\n\
                     --width DEGREES    how wide the monitor straight ahead looks (default 40)\n\
                     --predict-ms MS    how far ahead the drawn pose is predicted (default 30)\n\
                     --force-host-render  skip the firmware check (2.1.0+)\n\
                     --recenter         recenter a running xr-warp (same as SIGUSR1)\n\
                     --preview OUTPUT   no glasses: draw on this Hyprland output, head swaying\n\n\
                     Ctrl+C (SIGINT/SIGTERM) quits and puts the glasses back."
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other} (see --help)"),
        }
    }
    Ok(a)
}

/// What we change on the glasses and in Hyprland, kept on disk until it is put back, so a run that dies
/// is undone by the next one.
fn state_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(Into::into)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state"));
    base.join("xr-warp/before.json")
}

fn save_state(v: &Value) {
    let p = state_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = std::fs::write(&p, serde_json::to_vec_pretty(v).unwrap());
}

/// Brightness and tint, remembered because the glasses don't report them (defaults 6 and 1).
fn settings_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(Into::into)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("xr-warp/settings.json")
}

fn load_levels() -> (u32, u32) {
    let v: Value = std::fs::read(settings_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    (v["brightness"].as_u64().unwrap_or(6) as u32, v["tint"].as_u64().unwrap_or(1) as u32)
}

fn save_levels(brightness: u32, tint: u32) {
    let p = settings_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = std::fs::write(&p, serde_json::to_vec_pretty(&json!({ "brightness": brightness, "tint": tint })).unwrap());
}

/// Where the head points, degrees (yaw right +, pitch up +).
fn gaze(q: DQuat) -> (f64, f64) {
    let f = q * glam::DVec3::NEG_Z;
    (f.x.atan2(-f.z).to_degrees(), f.y.clamp(-1.0, 1.0).asin().to_degrees())
}

fn wait_for_glasses_mode(w: u32, h: u32, hz: u32, timeout: Duration) -> Result<hypr::Monitor> {
    let end = Instant::now() + timeout;
    loop {
        if let Some(m) = hypr::glasses()? {
            if m.offers(w, h, hz) {
                return Ok(m);
            }
        }
        if Instant::now() > end {
            bail!("the glasses never offered {w}x{h}@{hz}");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The monitors to show (all enabled ones but the glasses), placed by their Hyprland layout: the one
/// straight ahead spans `width_deg`, the rest keep their sizes and positions relative to it.
fn layout(monitors: &[hypr::Monitor], center: Option<&str>, width_deg: f64) -> Result<Vec<(hypr::Monitor, (f64, f64), (f64, f64))>> {
    let shown: Vec<_> = monitors.iter().filter(|m| !m.disabled && !m.is_glasses()).cloned().collect();
    if shown.is_empty() {
        bail!("no monitors to show (only the glasses are on)");
    }
    let mid = match center {
        Some(n) => shown.iter().find(|m| m.name == n).with_context(|| format!("no monitor {n}"))?,
        None => shown.iter().find(|m| m.focused).unwrap_or(&shown[0]),
    };
    let (mw, mh) = mid.logical_size();
    let (cx, cy) = (mid.x as f64 + mw / 2.0, mid.y as f64 + mh / 2.0);
    let k = width_deg / mw; // degrees per logical pixel
    Ok(shown
        .into_iter()
        .map(|m| {
            let (w, h) = m.logical_size();
            let yaw = ((m.x as f64 - cx) * k, (m.x as f64 + w - cx) * k);
            let pitch = (-(m.y as f64 + h - cy) * k, -(m.y as f64 - cy) * k);
            (m, yaw, pitch)
        })
        .collect())
}

fn main() -> Result<()> {
    let args = parse_args()?;
    unsafe {
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1] {
            libc::signal(s, on_signal as *const () as libc::sighandler_t);
        }
    }
    now_s();
    hypr::pick_instance()?;
    if let Some(out) = &args.preview {
        return preview(&args, out);
    }
    let control = control::Conn::start("control", false);

    // A run that died left the glasses in host render (scene mode 1): end it before anything else.
    let earlier: Option<Value> = std::fs::read(state_path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(e) = &earlier {
        eprintln!("an earlier run didn't finish: undoing it ({})", state_path().display());
        if (e["host_render"].as_bool() == Some(true) || e["netlog"].as_bool() == Some(true)) && control.wait_connected(Duration::from_secs(10)) {
            if e["netlog"].as_bool() == Some(true) {
                control.transact(netlog::COMMAND, &control::action_body(), Duration::from_secs(3));
            }
            control.transact(hostrender::SCENE_MODE, &control::action_body(), Duration::from_secs(3));
        }
    }

    let mut glasses = hypr::glasses()?.context("no XREAL glasses among Hyprland's monitors (plugged in, display on?)")?;
    eprintln!("glasses: {} ({}) at {}", glasses.name, glasses.description, glasses.mode_string());
    if !control.wait_connected(Duration::from_secs(10)) {
        bail!("the glasses' control port (169.254.2.1:52999) doesn't answer");
    }

    // 1. Firmware: host render is known on 2.1.0+.
    let firmware = match control.get(control::SOFTWARE_VERSION) {
        Some(control::Response::Text(v)) => v,
        r => bail!("couldn't read the glasses' firmware version: {r:?}"),
    };
    eprintln!("firmware {firmware}");
    if !hostrender::firmware_supports_host_render(&firmware) && !args.force_host_render {
        bail!("host render needs glasses firmware 2.1.0 or later (these have {firmware}); --force-host-render to try anyway");
    }

    // 2. Factory calibration: the displays' real angle, their mount on the IMU, the gyro's temperature table.
    let tracker = Arc::new(tracker::HeadTracker::default());
    let mut tan_x = hostrender::DEFAULT_TAN_X;
    match control.transact(control::CONFIG, &control::get_body(), Duration::from_secs(5)).map(|b| control::parse_response(&b)) {
        Some(control::Response::Text(json)) => {
            let cache = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/xr-warp");
            let _ = std::fs::create_dir_all(&cache);
            let _ = std::fs::write(cache.join("factory-calibration.json"), &json);
            let v: Value = serde_json::from_str(&json).unwrap_or(Value::Null);
            if let Some(t) = hostrender::tan_x_from_calibration(&v) {
                tan_x = t;
            }
            if let Some(r) = hostrender::display_rotation_from_calibration(&v) {
                let q = tracker::HeadTracker::render_mount(r);
                tracker.set_factory_mount(q);
                eprintln!("displays' axes from the factory calibration: {:.2}° from the sensor", 2.0 * q.w.abs().min(1.0).acos().to_degrees());
            }
            if let Some(t) = hostrender::gyro_temperature_table(&v) {
                eprintln!("gyro offset follows the factory temperature table ({} points)", t.len());
                tracker.set_temperature_table(&t);
            }
        }
        r => eprintln!("no factory calibration from the glasses ({r:?}); using defaults"),
    }
    let tan = (tan_x, tan_x * 1200.0 / 1920.0);
    eprintln!("picture spans {:.1}° x {:.1}°", 2.0 * tan.0.atan().to_degrees(), 2.0 * tan.1.atan().to_degrees());

    // 3. What we change, kept until put back.
    let before = match &earlier {
        Some(e) => e.clone(),
        None => json!({
            "aspect": control.get(control::GET_ASPECT).and_then(|r| r.number()),
            "spatial": control.get(control::GET_SPATIAL_MODE).and_then(|r| r.number()),
            "stabilizer": control.get(control::GET_STABILIZER).and_then(|r| r.number()),
            "hypr_mode": glasses.mode_string(),
            "hypr_disabled": glasses.disabled,
            "host_render": false,
        }),
    };
    let mut state = before.clone();
    save_state(&state);
    eprintln!("before: {before}");

    // Everything from here is put back below, also when a step fails.
    let result = (|| -> Result<()> {
        // 4. The panel's own 16:10 shape (1920x1200), then that mode in Hyprland at scale 1, 60 Hz
        //    (host render takes 60 or 72 Hz only).
        if !glasses.offers(1920, 1200, 60) {
            eprintln!("switching the glasses to 16:10");
            control.set(control::SET_ASPECT, control::ASPECT_16_10);
            glasses = wait_for_glasses_mode(1920, 1200, 60, Duration::from_secs(15))?;
        }
        if !glasses.runs(1920, 1200, 60.0) {
            hypr::set_mode(&glasses, "1920x1200@60")?;
            let end = Instant::now() + Duration::from_secs(8);
            loop {
                std::thread::sleep(Duration::from_millis(300));
                glasses = hypr::glasses()?.context("the glasses' monitor went away")?;
                if glasses.runs(1920, 1200, 60.0) {
                    break;
                }
                if Instant::now() > end {
                    if glasses.disabled {
                        bail!("Hyprland won't turn the glasses' monitor on: it probably sees them as a non-desktop (VR) display. \
                               If an EDID override is set, reset it: sudo sh -c 'for f in /sys/kernel/debug/dri/*/{}/edid_override; do echo reset > \"$f\"; done' and replug", glasses.name);
                    }
                    bail!("the glasses' monitor didn't take 1920x1200@60 at scale 1 (now {} scale {})", glasses.mode_string(), glasses.scale);
                }
            }
            std::thread::sleep(Duration::from_secs(1)); // Hyprland settles the new mode
        }

        // 5. Follow mode with the stabilizer off (stabilizer first: on the 1S it drops Anchor to Follow).
        control.set(control::SET_STABILIZER, 0);
        control.set(control::SET_SPATIAL_MODE, control::FOLLOW);

        run(&args, &control, &tracker, tan, &mut state)
    })();

    // Put everything back.
    eprintln!("putting the glasses back");
    if state["netlog"].as_bool() == Some(true) {
        control.transact(netlog::COMMAND, &control::action_body(), Duration::from_secs(3));
    }
    if state["host_render"].as_bool() == Some(true) {
        control.transact(hostrender::SCENE_MODE, &control::action_body(), Duration::from_secs(3));
        eprintln!("host render off: scene mode 0");
    }
    if let Some(v) = before["stabilizer"].as_u64() {
        control.set(control::SET_STABILIZER, v as u32);
    }
    if let Some(v) = before["spatial"].as_u64() {
        control.set(control::SET_SPATIAL_MODE, v as u32);
    }
    let aspect_back = before["aspect"].as_u64().filter(|&a| a as u32 != control::ASPECT_16_10);
    if let Some(a) = aspect_back {
        control.set(control::SET_ASPECT, a as u32);
        std::thread::sleep(Duration::from_secs(3));
    }
    if before["hypr_disabled"].as_bool() == Some(true) {
        if let Ok(Some(g)) = hypr::glasses() {
            if !g.disabled {
                let _ = hypr::disable(&g);
            }
        }
    } else if let (Some(mode), Ok(Some(g))) = (before["hypr_mode"].as_str(), hypr::glasses()) {
        if g.mode_string() != mode {
            let (w, rest) = mode.split_once('x').unwrap_or(("0", "0@0"));
            let (h, hz) = rest.split_once('@').unwrap_or(("0", "0"));
            let (w, h, hz) = (w.parse().unwrap_or(0), h.parse().unwrap_or(0), hz.parse().unwrap_or(0));
            match wait_for_glasses_mode(w, h, hz, Duration::from_secs(8)) {
                Ok(g) => {
                    let _ = hypr::set_mode(&g, mode);
                }
                Err(e) => eprintln!("couldn't put the glasses' mode back to {mode}: {e}"),
            }
        }
    }
    let _ = std::fs::remove_file(state_path());
    control.stop();
    eprintln!("done");
    result
}

fn run(args: &Args, control: &Arc<control::Conn>, tracker: &Arc<tracker::HeadTracker>, tan: (f64, f64), state: &mut Value) -> Result<()> {
    let running = Arc::new(AtomicBool::new(true));
    let glasses = hypr::glasses()?.context("the glasses' monitor went away")?;
    let monitors = hypr::monitors()?;
    let placed = layout(&monitors, args.center.as_deref(), args.width_deg)?;
    let screens: Vec<render::Screen> = placed
        .into_iter()
        .map(|(m, yaw, pitch)| {
            eprintln!("{}: {}x{} → yaw {:.1}°…{:.1}°, pitch {:.1}°…{:.1}°", m.name, m.width, m.height, yaw.0, yaw.1, pitch.0, pitch.1);
            render::Screen { source: capture::start(m.name.clone(), running.clone()), name: m.name, yaw, pitch }
        })
        .collect();

    // Head tracking; once host render is on, every sample's pose also goes to the glasses.
    let poses: Arc<OnceLock<Arc<control::Conn>>> = Arc::new(OnceLock::new());
    {
        let (tracker, poses) = (tracker.clone(), poses.clone());
        imu::start(running.clone(), move |s, t| {
            tracker.ingest(s, t);
            if let Some(link) = poses.get() {
                let (q, ready) = tracker.latest();
                if ready {
                    link.send(&hostrender::pose_message(quat4(q), s.timestamp_ns));
                }
            }
        });
    }

    // Buttons: from the glasses' own log, when the firewall lets it through.
    let (events_tx, events) = std::sync::mpsc::channel();
    let buttons = match netlog::firewall_blocks() {
        Some(why) => {
            eprintln!("glasses' buttons off: {why}");
            false
        }
        None => {
            let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/xr-warp");
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join(format!("glasses-log-{}.txt", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()));
            match netlog::listen(path.clone(), events_tx) {
                Ok(()) => {
                    eprintln!("the glasses' own log: {}", path.display());
                    true
                }
                Err(e) => {
                    eprintln!("glasses' buttons off: can't listen on port {} ({e})", netlog::PORT);
                    false
                }
            }
        }
    };
    let (brightness, tint) = load_levels();
    let mut menu = menu::Menu::new(brightness, tint);
    // Settings go to the glasses one at a time, off the render loop.
    let (settings_tx, settings_rx) = std::sync::mpsc::channel::<(u16, u32)>();
    {
        let c = control.clone();
        std::thread::Builder::new()
            .name("xr.settings".into())
            .spawn(move || {
                for (cmd, v) in settings_rx {
                    match c.set(cmd, v) {
                        Some(control::Response::Status(0)) => {}
                        r => eprintln!("setting 0x{cmd:04X} to {v}: {r:?}"),
                    }
                }
            })
            .unwrap();
    }
    let mut held: Option<bool> = None;

    let mut r = render::Renderer::new(&glasses.name, &screens)?;
    if r.width != 1920 || r.height != 1200 {
        eprintln!("warning: drawing {}x{}, host render expects 1920x1200", r.width, r.height);
    }
    let started = Instant::now();
    let mut engaged = false;
    let mut stats_at = Instant::now();
    let mut frames_at_stats = 0;
    let predict = args.predict_ms / 1000.0;

    while RUNNING.load(Ordering::Relaxed) {
        if r.closed() {
            eprintln!("the overlay on the glasses was closed");
            break;
        }
        if RECENTER.swap(false, Ordering::Relaxed) {
            tracker.recenter();
            eprintln!("recentered");
        }
        // Host render goes on once frames carry their records (as the Mac app: after 2 s).
        if !engaged && started.elapsed() > Duration::from_secs(2) {
            engaged = true;
            state["host_render"] = json!(true);
            save_state(state);
            let _ = poses.set(control::Conn::start("poses", true));
            let hb = control.clone();
            std::thread::Builder::new()
                .name("xr.heartbeat".into())
                .spawn(move || {
                    while RUNNING.load(Ordering::Relaxed) {
                        hb.send(&hostrender::heartbeat(monotonic_ns()));
                        std::thread::sleep(Duration::from_millis(50));
                    }
                })
                .unwrap();
            if buttons {
                state["netlog"] = json!(true);
                save_state(state);
            }
            let c = control.clone();
            std::thread::spawn(move || {
                if buttons {
                    match c.set(netlog::COMMAND, 1) {
                        Some(control::Response::Status(0)) => eprintln!("the glasses' log is on: buttons work"),
                        r => eprintln!("the glasses' log didn't turn on ({r:?}): buttons won't work"),
                    }
                }
                match c.set(hostrender::SCENE_MODE, 1) {
                    Some(control::Response::Status(s)) if s != 0 => eprintln!("the glasses refused host render: status {s}"),
                    None => eprintln!("the glasses didn't answer the host render request"),
                    _ => {
                        c.send(&hostrender::late_warp_message());
                        eprintln!("host render on: scene mode 1, glasses mode LSR");
                    }
                }
            });
            // The remembered levels, so what the menu shows is what the glasses have.
            let _ = settings_tx.send((BRIGHTNESS, menu.brightness));
            let _ = settings_tx.send((TINT, menu.tint));
        }

        // Button presses from the glasses' log.
        while let Ok(ev) = events.try_recv() {
            match ev {
                netlog::Event::Key { key, event } => {
                    let (q, _) = tracker.latest();
                    for a in menu.key(key, event, gaze(q)) {
                        match a {
                            menu::Action::SetBrightness(b) => {
                                let _ = settings_tx.send((BRIGHTNESS, b));
                            }
                            menu::Action::SetTint(t) => {
                                let _ = settings_tx.send((TINT, t));
                            }
                            menu::Action::Recenter => {
                                tracker.recenter();
                                eprintln!("recentered (main button)");
                            }
                        }
                        save_levels(menu.brightness, menu.tint);
                    }
                }
                netlog::Event::Held(h, line) => {
                    if held != Some(h) {
                        held = Some(h);
                        if h {
                            eprintln!("the glasses are holding the picture (scene 1, our tracker)");
                        } else {
                            eprintln!("the glasses are NOT holding the picture: {line}");
                        }
                    }
                }
            }
        }

        // Late latch: the freshest pose, predicted a little ahead; the record names our pose stream only
        // while it is fed (else "no turn" and identity).
        let head = tracker.predicted(now_s() + predict);
        let named = poses.get().is_some_and(|p| p.fed());
        let q = if named { quat4(head) } else { [0.0, 0.0, 0.0, 1.0] };
        let record = hostrender::record_row(q, tan.0 as f32, tan.1 as f32, r.frame, named, r.width as usize);
        let check = r.frame % 600 == 10;
        // Always drawn from our pose (as the Mac app); without the stream the glasses show it as drawn.
        if let Some(px) = r.draw(&screens, menu.panel(), head, tan, record.as_deref(), check)? {
            let got: Vec<u8> = px.chunks(4).map(|p| (p[0] > 127) as u8).collect();
            let ok = hostrender::decode(&got).is_some() && record.as_ref().is_some_and(|rec| rec.chunks(4).map(|p| (p[0] > 127) as u8).eq(got.iter().copied()));
            eprintln!("frame record check: {}", if ok { "decodes exactly" } else { "FAILED: the glasses can't read it" });
        }

        if stats_at.elapsed() > Duration::from_secs(5) {
            let secs = stats_at.elapsed().as_secs_f64();
            let fps = (r.frame - frames_at_stats) as f64 / secs;
            let (samples, measured, bias) = tracker.stats();
            let mut line = format!("{fps:.0} fps, {samples} IMU samples, gyro bias {} ({:.3} {:.3} {:.3} °/s)", if measured { "measured" } else { "not yet measured" }, bias.x, bias.y, bias.z);
            if let Some(p) = poses.get() {
                let sent = p.sent.swap(0, Ordering::Relaxed);
                let dropped = p.dropped.swap(0, Ordering::Relaxed);
                line += &format!(", {:.0} poses/s ({dropped} not sent)", sent as f64 / secs);
            }
            let caps: Vec<String> = screens.iter().map(|s| format!("{} {}", s.name, s.source.lock().unwrap().frames)).collect();
            eprintln!("{line}; captured frames: {}", caps.join(", "));
            stats_at = Instant::now();
            frames_at_stats = r.frame;
        }
    }
    running.store(false, Ordering::Relaxed);
    if let Some(p) = poses.get() {
        p.stop();
    }
    drop(r);
    Ok(())
}

/// Without glasses: draws on `output` with the head swaying ±15° (captures, layout, rendering and the
/// frame record checked; nothing is sent anywhere).
fn preview(args: &Args, output: &str) -> Result<()> {
    let running = Arc::new(AtomicBool::new(true));
    let monitors: Vec<_> = hypr::monitors()?.into_iter().filter(|m| m.name != output).collect();
    let screens: Vec<render::Screen> = layout(&monitors, args.center.as_deref(), args.width_deg)?
        .into_iter()
        .map(|(m, yaw, pitch)| {
            eprintln!("{}: {}x{} → yaw {:.1}°…{:.1}°, pitch {:.1}°…{:.1}°", m.name, m.width, m.height, yaw.0, yaw.1, pitch.0, pitch.1);
            render::Screen { source: capture::start(m.name.clone(), running.clone()), name: m.name, yaw, pitch }
        })
        .collect();
    let mut r = render::Renderer::new(output, &screens)?;
    let mut menu = menu::Menu::new(4, 1);
    let tan = (hostrender::DEFAULT_TAN_X, hostrender::DEFAULT_TAN_X * 1200.0 / 1920.0);
    while RUNNING.load(Ordering::Relaxed) && !r.closed() {
        let t = now_s();
        let head = DQuat::from_axis_angle(glam::DVec3::Y, (15f64).to_radians() * (t * 0.5).sin());
        // Every 5 s a simulated brightness press (opens the menu where the head points), then one step up.
        if r.frame % 300 == 60 {
            menu.key(menu::KEY_UP, menu::CLICK, gaze(head));
        } else if r.frame % 300 == 120 {
            menu.key(menu::KEY_UP, menu::CLICK, gaze(head));
        }
        let record = hostrender::record_row(quat4(head), tan.0 as f32, tan.1 as f32, r.frame, true, r.width as usize);
        if let Some(px) = r.draw(&screens, menu.panel(), head, tan, record.as_deref(), r.frame % 120 == 10)? {
            let got: Vec<u8> = px.chunks(4).map(|p| (p[0] > 127) as u8).collect();
            let caps: Vec<String> = screens.iter().map(|s| format!("{} {}", s.name, s.source.lock().unwrap().frames)).collect();
            eprintln!("frame {}: record {}; captured frames: {}", r.frame, if hostrender::decode(&got).is_some() { "decodes" } else { "does NOT decode" }, caps.join(", "));
        }
    }
    running.store(false, Ordering::Relaxed);
    Ok(())
}

fn quat4(q: DQuat) -> hostrender::Quat4 {
    [q.x as f32, q.y as f32, q.z as f32, q.w as f32]
}
