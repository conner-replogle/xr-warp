//! xr-warp: your connected monitors, held still around you in XREAL 1S glasses, on Hyprland.
//!
//! Anchoring and lens correction work as in the Mac app (xreal-spaces): host render. We track the head
//! from the glasses' IMU (Kalman filter with the factory calibration), draw every monitor from that pose
//! into a 1920x1200@60 frame spanning the displays' real angle, stamp the pose into the frame's top two
//! rows, and stream our pose to the glasses ~1000 times a second. The glasses' X1 re-aims each strip to
//! the newest pose just before it lights up and corrects for the lenses.
//!
//! Where the frames go: when Hyprland offers the glasses for lease (`wp_drm_lease_v1`; it does once the
//! EDID override marks them non-desktop, scripts/edid-override.sh), we lease their connector and drive it
//! through KMS ourselves (`render::Renderer::new_lease`): the glasses are no Hyprland monitor then.
//! Otherwise they are one, and we draw into a full-screen overlay on it. `--no-lease` forces the latter.

mod arrange_input;
mod capture;
mod cover;
mod dark;
mod ctl;
mod control;
mod desk;
mod displays;
mod edid;
mod hostrender;
mod hypr;
mod imu;
mod kms;
mod lease;
mod menu;
mod mouse;
mod netlog;
mod record;
mod render;
mod space;
mod status;
mod takeover;
mod tracker;
mod ui;

use anyhow::{bail, Context, Result};
use glam::DQuat;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Brightness 0–9 and tint 0 (lightest)–2: both work in host render, neither can be read back.
const BRIGHTNESS: u16 = 0x271C;
const TINT: u16 = 0x2727;

static RUNNING: AtomicBool = AtomicBool::new(true);
static RECENTER: AtomicBool = AtomicBool::new(false);
/// Level the view (toolbar, `--level`): how the glasses sit now counts as level.
pub static LEVEL: AtomicBool = AtomicBool::new(false);

/// Seconds on a monotonic clock (shared by the IMU thread and the renderer).
pub fn now_s() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

pub fn monotonic_ns() -> u64 {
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
    restore_only: bool,
    takeover: bool,
    takeover_preview: bool,
    /// Mirrored monitors keep showing (else they go dark).
    lit: bool,
    /// Never lease the glasses: draw on their Hyprland monitor even when they're offered for lease.
    no_lease: bool,
    /// Record from the start (`--record`); the options also hold for `--record-toggle`.
    record: bool,
    record_opts: record::Options,
}

fn parse_args() -> Result<Args> {
    let mut a = Args { center: None, width_deg: 40.0, predict_ms: 30.0, force_host_render: false, preview: None, restore_only: false, takeover: false, takeover_preview: false, lit: false, no_lease: false, record: false, record_opts: record::Options::default() };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--center" => a.center = Some(it.next().context("--center NAME")?),
            "--width" => a.width_deg = it.next().context("--width DEGREES")?.parse()?,
            "--predict-ms" => a.predict_ms = it.next().context("--predict-ms MS")?.parse()?,
            "--force-host-render" => a.force_host_render = true,
            "--restore" => a.restore_only = true,
            // Glasses mode: the real monitors go dark and their workspaces move into the glasses.
            // Off by default: the monitors stay on, mirrored in the glasses as they are.
            "--glasses-mode" => a.takeover = true,
            "--no-takeover" => a.takeover = false,
            "--lit" => a.lit = true,
            "--no-lease" => a.no_lease = true,
            "--record" => {
                a.record = true;
                if let Some(p) = it.next_if(|n| !n.starts_with('-')) {
                    a.record_opts.path = Some(p.into());
                }
            }
            "--record-view" => {
                let v = it.next().context("--record-view raw|smooth")?;
                a.record_opts.view = record::View::parse(&v).with_context(|| format!("--record-view raw|smooth, not {v}"))?;
            }
            "--record-fps" => a.record_opts.fps = it.next().context("--record-fps N")?.parse()?,
            "--record-audio" => a.record_opts.audio = true,
            "--record-mute" => a.record_opts.audio = false,
            "--record-toggle" => {
                // Start or stop recording a running xr-warp (a key binding):
                // `--record-toggle [raw|smooth] [audio|mute]`.
                let mut cmd = String::from("record");
                while let Some(w) = it.next_if(|n| !n.starts_with('-')) {
                    cmd.push(' ');
                    cmd.push_str(&w);
                }
                ctl_and_exit(&cmd);
            }
            "--takeover" => a.takeover_preview = true,
            "--stop" => {
                // Stop a running xr-warp (it puts everything back); if none runs, put back what a dead
                // one left. For the escape key binding.
                if signal_others(libc::SIGTERM) > 0 {
                    std::process::exit(0);
                }
                a.restore_only = true;
            }
            "--preview" => a.preview = Some(it.next().context("--preview OUTPUT")?),
            "--send" | "--arrange" | "--level" => {
                // The active window into the space where you look, or back (Super+Alt+P); arrange
                // mode on or off (Super+Alt+Q). For key bindings.
                ctl_and_exit(arg.trim_start_matches("--"));
            }
            "--recenter" => {
                // Tell a running xr-warp to recenter (for a Hyprland key binding).
                std::process::exit(if signal_others(libc::SIGUSR1) > 0 { 0 } else { 1 });
            }
            "-h" | "--help" => {
                println!(
                    "xr-warp: your monitors around you in XREAL 1S glasses (host render)\n\n\
                     --center NAME      the monitor straight ahead (default: the focused one)\n\
                     --width DEGREES    how wide the monitor straight ahead looks (default 40)\n\
                     --predict-ms MS    how far ahead the drawn pose is predicted (default 30)\n\
                     --force-host-render  skip the firmware check (2.1.0+)\n\
                     --recenter         recenter a running xr-warp (same as SIGUSR1)\n\
                     --level            a running xr-warp: straight ahead and screens at eye height from where you look\n\
                     --send             the active window into the space where you look, or back\n\
                     --arrange          the cursor out into the space where you look, or back\n\
                     --restore          only put back what a run that died left (monitors, glasses)\n\
                     --stop             stop a running xr-warp, or --restore if none runs\n\
                     --glasses-mode     monitors dark, workspaces moved in (default: mirrored)\n\
                     --lit              mirrored monitors stay lit (default: they go dark)\n\
                     --no-lease         draw on the glasses' Hyprland monitor even if they're offered for lease\n\
                     --record [FILE|DIR]  record what the glasses show from the start (default ~/Videos/xr-warp-DATE.mp4)\n\
                     --record-view V    smooth (default: an eased, level, wider 1920x1080 camera) or raw (the glasses' frame)\n\
                     --record-fps N     video frame rate (default: raw 60, smooth 30)\n\
                     --record-mute      without the desktop's sound (recorded by default)\n\
                     --record-toggle [raw|smooth] [audio|mute]  start or stop recording a running xr-warp\n\
                     --preview OUTPUT   no glasses: draw on this Hyprland output, head swaying\n\n\
                     xr-warp edid-patch [IN [OUT]]  write the glasses' EDID marked as a headset (non-desktop),\n\
                     \x20                             for scripts/edid-override.sh (IN: the glasses' connector\n\
                     \x20                             in sysfs; OUT: edid/xreal-1s-hmd.bin)\n\
                     xr-warp lease-offers           what Hyprland offers for DRM lease, and which are the glasses\n\n\
                     Ctrl+C (SIGINT/SIGTERM) quits and puts the glasses back."
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other} (see --help)"),
        }
    }
    Ok(a)
}

fn ctl_and_exit(cmd: &str) -> ! {
    match ctl::ask(cmd) {
        Ok(a) if a.starts_with("ok") => {
            println!("{a}");
            std::process::exit(0);
        }
        Ok(a) => {
            eprintln!("{a}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
    }
}

/// Sends `sig` to every other process named xr-warp (not this one: `pkill` would match it too).
fn signal_others(sig: libc::c_int) -> usize {
    let me = std::process::id();
    let mut n = 0;
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == me || std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| c.trim() != "xr-warp").unwrap_or(true) {
            continue;
        }
        if unsafe { libc::kill(pid as i32, sig) } == 0 {
            n += 1;
        }
    }
    n
}

/// What we change on the glasses and in Hyprland, kept on disk until it is put back, so a run that dies
/// is undone by the next one.
fn state_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(Into::into)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state"));
    base.join("xr-warp/before.json")
}

fn cache_dir() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache"));
    base.join("xr-warp")
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn load_state() -> Option<Value> {
    std::fs::read(state_path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
}

fn save_state(v: &Value) {
    write_atomic(&state_path(), &serde_json::to_vec_pretty(v).unwrap());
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
    write_atomic(&settings_path(), &serde_json::to_vec_pretty(&json!({ "brightness": brightness, "tint": tint })).unwrap());
}

/// Where the head points, degrees (yaw right +, pitch up +).
pub fn gaze(q: DQuat) -> (f64, f64) {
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

/// A control request answered from the desk.
fn answer(
    req: ctl::Request,
    desk: &mut desk::Desk,
    rec: &mut record::Session,
    r: &mut render::Renderer,
    look_override: Option<&mut Option<(f64, f64)>>,
) {
    let words: Vec<&str> = req.command.split_whitespace().collect();
    let text = match words.first().copied().unwrap_or("") {
        // Space input from a script (`ev move DX DY`, `ev down|up|right`, `ev wheel N`,
        // `ev key CODE`): for testing where no real mouse gives relative motion.
        "ev" => match desk::script_event(&words[1..]) {
            Some(evs) => desk.inject(evs),
            None => "error: ev move DX DY | down | up | right | wheel N | key CODE | mods N".into(),
        },
        "mouse" => desk.sim_mouse(&words[1..]),
        "state" => desk.state_json(),
        // `look YAW PITCH`: the head held turned there (--preview only).
        "look" => match (words.get(1).and_then(|v| v.parse::<f64>().ok()), words.get(2).and_then(|v| v.parse::<f64>().ok())) {
            (Some(y), Some(p)) => {
                if let Some(slot) = look_override {
                    *slot = Some((y, p));
                }
                "ok".into()
            }
            _ => "error: look YAW PITCH".into(),
        },
        "send" => desk.send_active(),
        "record" => rec.command(r, &words[1..]),
        "arrange" => desk.toggle_arrange(),
        "recenter" => {
            RECENTER.store(true, Ordering::Relaxed);
            "ok".into()
        }
        "level" => {
            LEVEL.store(true, Ordering::Relaxed);
            "ok: levelled".into()
        }
        other => format!("error: unknown command {other:?}"),
    };
    eprintln!("[ctl] {}: {text}", req.command);
    let _ = req.reply.send(text);
}

/// The glasses-buttons menu as a picture on the sphere (zero-copy Arc clone).
fn menu_sprite(menu: &mut menu::Menu) -> Option<ui::Sprite> {
    let p = menu.panel()?;
    Some(ui::Sprite { key: p.key.clone(), rgba: Arc::clone(&p.rgba), w: p.width, h: p.height, yaw: p.yaw, pitch: p.pitch })
}

/// `xr-warp edid-patch [IN [OUT]]`, `xr-warp lease-offers`: tools for the lease setup, no glasses needed.
fn subcommand() -> Option<Result<()>> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some("edid-patch") => Some(edid_patch(argv.get(1).map(String::as_str), argv.get(2).map(String::as_str))),
        Some("lease-offers") => Some(lease_offers()),
        _ => None,
    }
}

/// Writes the glasses' EDID with a DisplayID "head-mounted (AR)" block appended, so the kernel marks the
/// connector non-desktop and Hyprland offers it for lease instead of using it as a monitor.
fn edid_patch(input: Option<&str>, output: Option<&str>) -> Result<()> {
    let input = match input {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let (card, conn) = lease::xreal_connector().context("no connected XREAL glasses in /sys/class/drm; give the EDID file: xr-warp edid-patch IN [OUT]")?;
            std::path::PathBuf::from(format!("/sys/class/drm/{card}-{conn}/edid"))
        }
    };
    let output = std::path::PathBuf::from(output.unwrap_or("edid/xreal-1s-hmd.bin"));
    let orig = std::fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
    let patched = edid::make_non_desktop(&orig, edid::PRIMARY_USE_HMD_AR).with_context(|| format!("{} isn't a valid EDID", input.display()))?;
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&output, &patched).with_context(|| format!("writing {}", output.display()))?;
    let note = if patched.len() == orig.len() { " (it already was marked as a headset)" } else { "" };
    println!("{} -> {} ({} bytes){note}", input.display(), output.display(), patched.len());
    Ok(())
}

fn lease_offers() -> Result<()> {
    hypr::pick_instance()?;
    let conn = lease::xreal_connector();
    match &conn {
        Some((card, c)) => println!("glasses connector (sysfs): {card}-{c}"),
        None => println!("glasses connector (sysfs): none connected"),
    }
    let offers = lease::offers()?;
    if offers.is_empty() {
        println!("nothing offered for lease (is the EDID override applied and the glasses replugged? scripts/edid-override.sh status)");
    }
    for o in offers {
        let mark = if lease::is_glasses(&o, conn.as_ref().map(|c| c.1.as_str())) { "  <- the glasses" } else { "" };
        println!("offered: {} ({}), connector {}{mark}", o.name, o.description, o.connector_id);
    }
    Ok(())
}

fn main() -> Result<()> {
    if let Some(r) = subcommand() {
        return r;
    }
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
    status::set(&[("phase", json!("starting"))]);
    let result = glasses_main(&args);
    ctl::remove();
    match &result {
        Ok(()) => status::remove(),
        Err(e) => status::set(&[("phase", json!("failed")), ("error", json!(format!("{e:#}")))]),
    }
    result
}

/// Our Hyprland plugin (the mouse, windows in the space), loaded if it isn't.
fn load_plugin() {
    if let Err(e) = hypr::ensure_plugin(mouse::PROTOCOL) {
        eprintln!("no xr-warp Hyprland plugin: {e:#}");
    }
}

fn glasses_main(args: &Args) -> Result<()> {
    let control = control::Conn::start("control", false);

    if args.restore_only {
        displays::clean_up_leftovers();
        let Some(e) = load_state() else {
            eprintln!("nothing to put back");
            return Ok(());
        };
        restore(&control, &e, Duration::from_secs(3)); // the monitors first, then the glasses if they answer
        control.stop();
        return Ok(());
    }

    // Our Hyprland plugin first: loading it makes Hyprland reload its config, which puts every
    // monitor back to its rule (the glasses' mode, scale and place undone if they were set already).
    load_plugin();

    // A run that died left the glasses in host render (scene mode 1): end it before anything else.
    let mut earlier = load_state();
    if let Some(e) = earlier.as_mut() {
        eprintln!("an earlier run didn't finish: undoing it ({})", state_path().display());
        if let Some(plan) = e.as_object_mut().and_then(|o| o.remove("takeover")) {
            takeover::release(&plan);
        }
        if (e["host_render"].as_bool() == Some(true) || e["netlog"].as_bool() == Some(true)) && control.wait_connected(Duration::from_secs(10)) {
            if e["netlog"].as_bool() == Some(true) {
                control.transact(netlog::COMMAND, &control::action_body(), Duration::from_secs(3));
            }
            control.transact(hostrender::SCENE_MODE, &control::action_body(), Duration::from_secs(3));
        }
    }

    displays::clean_up_leftovers();
    // Offered for lease (non-desktop, through the EDID override): we drive the glasses through KMS and
    // they are no Hyprland monitor. Else they are one, and we draw on it.
    let offer = if args.no_lease {
        None
    } else {
        lease::glasses_offer().unwrap_or_else(|e| {
            eprintln!("no DRM lease ({e}): drawing on the glasses' Hyprland monitor");
            None
        })
    };
    let mut glasses = match &offer {
        Some(o) => lease_placeholder(o),
        None => match hypr::glasses()? {
            Some(g) => g,
            None => match lease::xreal_connector() {
                Some((_, conn)) => bail!(
                    "the glasses ({conn}) are connected, but Hyprland neither has them as a monitor nor offers them for lease. \
                     After applying the EDID override they need a replug (sudo scripts/edid-override.sh replug); \
                     to use them as a monitor again: sudo scripts/edid-override.sh reset"
                ),
                None => bail!("no XREAL glasses among Hyprland's monitors (plugged in, display on?)"),
            },
        },
    };
    match &offer {
        Some(o) => eprintln!("glasses: {} ({}), offered for lease: driving them through KMS", o.name, o.description),
        None => eprintln!("glasses: {} ({}) at {}", glasses.name, glasses.description, glasses.mode_string()),
    }
    status::set(&[("output", json!(glasses.name)), ("model", json!(glasses.description)), ("backend", json!(if offer.is_some() { "lease" } else { "layer" }))]);
    if !control.wait_connected(Duration::from_secs(10)) {
        bail!("the glasses' control port (169.254.2.1:52999) doesn't answer");
    }

    // 1. Firmware: host render is known on 2.1.0+.
    let firmware = match control.get(control::SOFTWARE_VERSION) {
        Some(control::Response::Text(v)) => v,
        r => bail!("couldn't read the glasses' firmware version: {r:?}"),
    };
    eprintln!("firmware {firmware}");
    status::set(&[("firmware", json!(firmware))]);
    if !hostrender::firmware_supports_host_render(&firmware) && !args.force_host_render {
        bail!("host render needs glasses firmware 2.1.0 or later (these have {firmware}); --force-host-render to try anyway");
    }

    // 2. Factory calibration: the displays' real angle, their mount on the IMU, the gyro's temperature table.
    let tracker = Arc::new(tracker::HeadTracker::default());
    // A level from before (it tilted the poses and threw off the glasses' own correction) is gone.
    let _ = std::fs::remove_file(state_path().with_file_name("level.json"));
    let mut tan_x = hostrender::DEFAULT_TAN_X;
    match control.transact(control::CONFIG, &control::get_body(), Duration::from_secs(5)).map(|b| control::parse_response(&b)) {
        Some(control::Response::Text(json)) => {
            let cache = cache_dir();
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
        // Leased: nothing of Hyprland's changes for the glasses (they aren't its monitor).
        None if offer.is_some() => json!({
            "aspect": control.get(control::GET_ASPECT).and_then(|r| r.number()),
            "spatial": control.get(control::GET_SPATIAL_MODE).and_then(|r| r.number()),
            "stabilizer": control.get(control::GET_STABILIZER).and_then(|r| r.number()),
            "screen_size": control.get_float(control::GET_SCREEN_SIZE),
            "lease": glasses.name,
            "host_render": false,
        }),
        None => json!({
            "aspect": control.get(control::GET_ASPECT).and_then(|r| r.number()),
            "spatial": control.get(control::GET_SPATIAL_MODE).and_then(|r| r.number()),
            "stabilizer": control.get(control::GET_STABILIZER).and_then(|r| r.number()),
            "screen_size": control.get_float(control::GET_SCREEN_SIZE),
            "hypr_mode": glasses.mode_string(),
            "hypr_pos": format!("{}x{}", glasses.x, glasses.y),
            "hypr_disabled": glasses.disabled,
            "host_render": false,
        }),
    };
    let mut state = before.clone();
    save_state(&state);
    eprintln!("before: {before}");

    // Everything from here is put back below, also when a step fails.
    let mut restored = false;
    let mut disconnected = false;
    let result = (|| -> Result<()> {
        // 4. Leased: the panel's own 16:10 shape on the glasses, then the lease (the mode is set through
        //    KMS when the first frame is drawn: render::LEASE_MODE, 60 Hz as below).
        let mut leased = None;
        if let Some(o) = &offer {
            if control.get(control::GET_ASPECT).and_then(|r| r.number()) != Some(control::ASPECT_16_10) {
                eprintln!("switching the glasses to 16:10");
                control.set(control::SET_ASPECT, control::ASPECT_16_10);
                std::thread::sleep(Duration::from_secs(3));
            }
            leased = Some(acquire_lease(&o.name, Duration::from_secs(10))?);
        }
        // 4. Else the panel's own 16:10 shape (1920x1200), then that mode in Hyprland at scale 1, 60 Hz
        //    (host render takes 60 or 72 Hz only).
        if leased.is_none() && !glasses.offers(1920, 1200, 60) {
            eprintln!("switching the glasses to 16:10");
            control.set(control::SET_ASPECT, control::ASPECT_16_10);
            glasses = wait_for_glasses_mode(1920, 1200, 60, Duration::from_secs(15))?;
        }
        // Always through off and on: a mode change alone (from 90 Hz, say) can leave the glasses reading
        // the old rate (their log said fps:89 while Hyprland said 60), and host render takes 60 or 72 only.
        if leased.is_none() {
            if !glasses.disabled {
                hypr::disable(&glasses)?;
                std::thread::sleep(Duration::from_millis(1500));
            }
            // Far from everything in the layout: nothing walks onto it (not the cursor, not a dragged
            // window), and the monitors' edges beside it are outer edges, off into the space.
            hypr::set_mode_at(&glasses, "1920x1200@60", GLASSES_AT)?;
            let end = Instant::now() + Duration::from_secs(8);
            loop {
                std::thread::sleep(Duration::from_millis(300));
                glasses = hypr::glasses()?.context("the glasses' monitor went away")?;
                if glasses.runs(1920, 1200, 60.0) {
                    break;
                }
                if Instant::now() > end {
                    if glasses.disabled {
                        bail!("Hyprland won't turn the glasses' monitor on: it probably sees them as a non-desktop (VR) display \
                               without offering them for lease (--no-lease?). To use them as a monitor: sudo scripts/edid-override.sh reset");
                    }
                    bail!("the glasses' monitor didn't take 1920x1200@60 at scale 1 (now {} scale {})", glasses.mode_string(), glasses.scale);
                }
            }
            std::thread::sleep(Duration::from_secs(1)); // Hyprland settles the new mode
        }

        // 5. Follow mode with the stabilizer off (stabilizer first: on the 1S it drops Anchor to Follow).
        for (what, cmd, v) in [("stabilizer off", control::SET_STABILIZER, 0), ("Follow mode", control::SET_SPATIAL_MODE, control::FOLLOW)] {
            match control.set(cmd, v) {
                Some(control::Response::Status(0)) => {}
                r => eprintln!("the glasses didn't take {what}: {r:?}"),
            }
        }
        // A picture size big enough that the glasses read the whole frame (and so our records).
        match control.get_float(control::GET_SCREEN_SIZE) {
            Some(size) if size < control::SCREEN_SIZE_FOR_HOST_RENDER => {
                match control.set_float(control::SET_SCREEN_SIZE, control::SCREEN_SIZE_FOR_HOST_RENDER) {
                    Some(control::Response::Status(0)) => eprintln!(
                        "the glasses' own picture size {size:.2} -> {:.2}: smaller, they can't read the records",
                        control::SCREEN_SIZE_FOR_HOST_RENDER
                    ),
                    r => eprintln!("the glasses didn't take picture size {:.2}: {r:?}", control::SCREEN_SIZE_FOR_HOST_RENDER),
                }
            }
            Some(_) => {}
            None => eprintln!("the glasses didn't say their picture size"),
        }

        // 6. Glasses mode: the monitors' workspaces into the glasses, the monitors dark.
        if args.takeover {
            let monitors = hypr::monitors()?;
            let plan = takeover::plan(&monitors, &glasses.name)?;
            state["takeover"] = plan.clone();
            save_state(&state);
            takeover::engage(&plan)?;
            let dark: Vec<(String, f64)> = takeover::real_monitors(&monitors, &glasses.name).into_iter().map(|m| (m.name, m.scale)).collect();
            eprintln!("glasses mode: {} into the glasses; {} to return", dark.iter().map(|d| d.0.as_str()).collect::<Vec<_>>().join(", "), cover::ESCAPE_KEYS);
            cover::start(dark)?;
        } else if !args.lit {
            // Mirrored: the monitors keep working, only their panels go black.
            let real: Vec<String> = takeover::real_monitors(&hypr::monitors()?, &glasses.name).into_iter().map(|m| m.name).collect();
            if let Err(e) = dark::start(real) {
                eprintln!("the monitors stay lit: {e:#}");
            }
        }

        run(args, &control, &tracker, tan, &mut state, glasses, leased, &mut restored, &mut disconnected)
    })();

    if !restored {
        let wait = if disconnected { Duration::ZERO } else { Duration::from_secs(3) };
        restore(&control, &state, wait);
    }
    control.stop();
    eprintln!("done");
    result
}

/// Puts back what `state` (the state file: what we found, plus what we turned on) says we changed, then
/// forgets it.
/// Where the cursor waits off every screen while the glasses are leased (see `run`).
const PARK_OUTPUT: &str = "XR-PARK";

fn restore(control: &control::Conn, state: &Value, wait: Duration) {
    status::set(&[("phase", json!("stopping")), ("host_render", json!(false)), ("held", Value::Null), ("fps", Value::Null), ("poses_per_s", Value::Null)]);
    // Your monitors first: they're what you see while the rest happens.
    dark::stop();
    let mut left = state.clone();
    if left.as_object_mut().and_then(|o| o.remove("park_output")).is_some() {
        let _ = hypr::remove_output(PARK_OUTPUT);
    }
    // Hyprland's side needs no glasses: our outputs go (a run cut short, by the glasses going away,
    // never closed them) and the cursor comes back onto a real monitor, never stranded on one of ours.
    displays::clean_up_leftovers();
    cursor_home();
    if let Some(plan) = left.as_object_mut().and_then(|o| o.remove("takeover")) {
        eprintln!("putting the monitors back");
        cover::stop();
        takeover::release(&plan);
    }
    // What the glasses didn't take stays in the state file, for the next start or `--restore` (a run that
    // ends because the glasses went away can't reach them).
    let keep = |left: &Value, why: &str| {
        eprintln!("{why}: the rest is put back at the next start, or with xr-warp --restore");
        save_state(left);
    };
    if !control.wait_connected(wait) {
        return keep(&left, "the glasses don't answer");
    }
    eprintln!("putting the glasses back");
    let mut answered = true;
    if state["netlog"].as_bool() == Some(true) {
        answered &= control.transact(netlog::COMMAND, &control::action_body(), Duration::from_secs(3)).is_some();
    }
    if state["host_render"].as_bool() == Some(true) {
        answered &= control.transact(hostrender::SCENE_MODE, &control::action_body(), Duration::from_secs(3)).is_some();
        eprintln!("host render off: scene mode 0");
    }
    if let Some(v) = state["stabilizer"].as_u64() {
        answered &= control.set(control::SET_STABILIZER, v as u32).is_some();
    }
    if let Some(v) = state["spatial"].as_u64() {
        answered &= control.set(control::SET_SPATIAL_MODE, v as u32).is_some();
    }
    if let Some(v) = state["screen_size"].as_f64() {
        if control.get_float(control::GET_SCREEN_SIZE).is_some_and(|now| (now as f64 - v).abs() > 1e-3) {
            answered &= control.set_float(control::SET_SCREEN_SIZE, v as f32).is_some();
        }
    }
    let aspect_back = state["aspect"].as_u64().filter(|&a| a as u32 != control::ASPECT_16_10);
    if let Some(a) = aspect_back {
        if control.set(control::SET_ASPECT, a as u32).is_some() {
            std::thread::sleep(Duration::from_secs(3));
        } else {
            answered = false;
        }
    }
    if !answered {
        return keep(&left, "the glasses stopped answering");
    }
    if state["hypr_disabled"].as_bool() == Some(true) {
        if let Ok(Some(g)) = hypr::glasses() {
            if !g.disabled {
                let _ = hypr::disable(&g);
            }
        }
    } else if let (Some(mode), Ok(Some(g))) = (state["hypr_mode"].as_str(), hypr::glasses()) {
        if g.mode_string() != mode {
            let (w, rest) = mode.split_once('x').unwrap_or(("0", "0@0"));
            let (h, hz) = rest.split_once('@').unwrap_or(("0", "0"));
            let (w, h, hz) = (w.parse().unwrap_or(0), h.parse().unwrap_or(0), hz.parse().unwrap_or(0));
            match wait_for_glasses_mode(w, h, hz, Duration::from_secs(8)) {
                Ok(g) => {
                    let _ = match state["hypr_pos"].as_str() {
                        Some(p) => hypr::set_mode_at(&g, mode, p),
                        None => hypr::set_mode(&g, mode),
                    };
                }
                Err(e) => eprintln!("couldn't put the glasses' mode back to {mode}: {e}"),
            }
        }
    }
    if let (Some(p), Ok(Some(g))) = (state["hypr_pos"].as_str(), hypr::glasses()) {
        if !g.disabled && format!("{}x{}", g.x, g.y) != p {
            let _ = hypr::set_mode_at(&g, &g.mode_string(), p);
        }
    }
    let _ = std::fs::remove_file(state_path());
}

/// The cursor onto a real monitor if it's anywhere else (an output of ours, the glasses', a gap).
fn cursor_home() {
    let (Ok((x, y)), Ok(mons)) = (hypr::cursor(), hypr::brief_monitors()) else { return };
    let glasses = hypr::glasses().ok().flatten().map(|g| g.name);
    let real: Vec<&hypr::Brief> = mons.iter().filter(|m| !m.name.starts_with("XR-") && Some(&m.name) != glasses.as_ref() && m.w > 0).collect();
    let on_real = real.iter().any(|m| x >= m.x as f64 && x < (m.x + m.w) as f64 && y >= m.y as f64 && y < (m.y + m.h) as f64);
    if let (false, Some(m)) = (on_real, real.first()) {
        let _ = hypr::warp_cursor(m.x + m.w / 2, m.y + m.h / 2);
        eprintln!("the cursor back onto {}", m.name);
    }
}

/// Where the glasses' output is in Hyprland's layout while xr-warp runs: far below everything.
const GLASSES_AT: &str = "0x20000";

/// LEASE: the glasses aren't a Hyprland monitor while leased, but code that takes the glasses' monitor
/// (desk, takeover: mostly for its name, to leave it out) still gets one: this stand-in, named as the
/// connector (e.g. DP-2), at the leased mode, disabled, at 0x0, no modes. No Hyprland monitor has its
/// name, and nothing may be asked of Hyprland about it.
fn lease_placeholder(o: &lease::Offer) -> hypr::Monitor {
    let (w, h, hz) = render::LEASE_MODE;
    hypr::Monitor {
        name: o.name.clone(),
        description: if o.description.to_ascii_uppercase().contains("XREAL") { o.description.clone() } else { format!("XREAL glasses (leased {})", o.name) },
        width: w,
        height: h,
        refresh: hz as f64,
        scale: 1.0,
        x: 0,
        y: 0,
        transform: 0,
        disabled: true,
        focused: false,
        active_workspace: 0,
        modes: vec![],
    }
}

/// Leases the connector `name`, again until `timeout` (it can be withdrawn and offered again while the
/// glasses change shape).
fn acquire_lease(name: &str, timeout: Duration) -> Result<lease::Lease> {
    let end = Instant::now() + timeout;
    loop {
        match lease::acquire(Some(name)) {
            Ok(l) => {
                eprintln!("leased {} (connector {}) from Hyprland", l.offer.name, l.offer.connector_id);
                return Ok(l);
            }
            Err(e) if Instant::now() > end => return Err(e).context("leasing the glasses"),
            Err(e) => {
                eprintln!("{e}; trying again");
                std::thread::sleep(Duration::from_millis(1000));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    args: &Args,
    control: &Arc<control::Conn>,
    tracker: &Arc<tracker::HeadTracker>,
    tan: (f64, f64),
    state: &mut Value,
    glasses: hypr::Monitor,
    leased: Option<lease::Lease>,
    restored: &mut bool,
    disconnected: &mut bool,
) -> Result<()> {
    let running = Arc::new(AtomicBool::new(true));
    let leased_mode = leased.is_some();
    // Layer: the glasses' monitor as Hyprland has it now. LEASE: the stand-in from glasses_main.
    let glasses = if leased.is_some() { glasses } else { hypr::glasses()?.context("the glasses' monitor went away")? };
    let monitors = hypr::monitors()?;
    // Leased, the glasses are no output of Hyprland's: the cursor needs somewhere out of sight to wait
    // while it's off every screen (and the space's input surface somewhere to be), a small headless
    // output far from everything. It goes when xr-warp does (`restore`, or `--restore` after a crash).
    let park = if leased.is_some() {
        hypr::create_headless(PARK_OUTPUT, "640x480@60", 1.0, 0, 20000).context("making the cursor's parking output")?;
        state["park_output"] = json!(PARK_OUTPUT);
        save_state(state);
        PARK_OUTPUT.to_string()
    } else {
        glasses.name.clone()
    };
    let mut desk = desk::Desk::new(&monitors, args.center.as_deref(), args.width_deg, &park)?;
    desk.start(running.clone());
    let requests = ctl::serve().map_err(|e| eprintln!("no control socket ({e:#}): --send and arrange won't work")).ok();
    status::set(&[("screens", json!(desk.space.items.iter().filter(|i| i.live()).map(|i| i.display.clone()).collect::<Vec<_>>()))]);

    // Head tracking; once host render is on, every sample's pose also goes to the glasses.
    let poses: Arc<OnceLock<Arc<control::Conn>>> = Arc::new(OnceLock::new());
    let imu_connected = {
        let (tracker, poses) = (tracker.clone(), poses.clone());
        let mut pose_buf = [0u8; 160];
        imu::start(running.clone(), move |s, t| {
            let (q, ready) = tracker.ingest(s, t);
            if ready {
                if let Some(link) = poses.get() {
                    link.send(hostrender::pose_message_into(quat4(q), s.timestamp_ns, &mut pose_buf));
                }
            }
        })
    };

    // Buttons: from the glasses' own log, when the firewall lets it through.
    let (events_tx, events) = std::sync::mpsc::channel();
    let buttons = match netlog::firewall_blocks() {
        Some(why) => {
            eprintln!("glasses' buttons off: {why}");
            status::set(&[("buttons_off", json!(why))]);
            false
        }
        None => {
            let dir = cache_dir();
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join(format!("glasses-log-{}.txt", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()));
            match netlog::listen(path.clone(), events_tx) {
                Ok(()) => {
                    eprintln!("the glasses' own log: {}", path.display());
                    true
                }
                Err(e) => {
                    eprintln!("glasses' buttons off: can't listen on port {} ({e})", netlog::PORT);
                    status::set(&[("buttons_off", json!(format!("can't listen on port {} ({e})", netlog::PORT)))]);
                    false
                }
            }
        }
    };
    let (brightness, tint) = load_levels();
    let mut menu = menu::Menu::new(brightness, tint);
    status::set(&[("buttons", json!(buttons)), ("brightness", json!(menu.brightness)), ("tint", json!(menu.tint))]);
    // Settings and level persistence go off the render loop.
    enum SettingJob {
        Glasses(u16, u32),
        SaveLevels(u32, u32),
    }
    let (settings_tx, settings_rx) = std::sync::mpsc::channel::<SettingJob>();
    {
        let c = control.clone();
        std::thread::Builder::new()
            .name("xr.settings".into())
            .spawn(move || {
                for job in settings_rx {
                    match job {
                        SettingJob::Glasses(cmd, v) => match c.set(cmd, v) {
                            Some(control::Response::Status(0)) => {}
                            r => eprintln!("setting 0x{cmd:04X} to {v}: {r:?}"),
                        },
                        SettingJob::SaveLevels(b, t) => save_levels(b, t),
                    }
                }
            })
            .unwrap();
    }
    let mut held: Option<bool> = None;
    // The glasses sometimes accept scene mode 1 but never read our records (also seen by the Mac app);
    // asking again (0, then 1: a repeated 1 is ignored) usually gets them there.
    const SCENE_RETRIES: u32 = 5;
    let mut scene_retries = 0;
    let mut scene_retry_at = Instant::now();

    // Only subscribe to Hyprland's event socket in takeover mode (otherwise the channel is never drained).
    let hypr_events = if state.get("takeover").is_some() {
        hypr::events().map_err(|e| eprintln!("no Hyprland events ({e:#}): workspaces Omarchy moves back won't be fixed")).ok()
    } else {
        None
    };
    let mut reassert_at: Option<Instant> = None;

    let mut r = match leased {
        Some(l) => render::Renderer::new_lease(l, render::LEASE_MODE)?,
        None => render::Renderer::new(&glasses.name)?,
    };
    if r.width != 1920 || r.height != 1200 {
        eprintln!("warning: drawing {}x{}, host render expects 1920x1200", r.width, r.height);
    }
    let mut rec = start_recording(args, &r);
    let started = Instant::now();
    let mut engaged = false;
    let mut stats_at = Instant::now();
    let mut frames_at_stats = 0;
    let (mut status_at, mut frames_at_status, mut poses_at_status, mut poses_at_stats) = (Instant::now(), 0, 0u32, 0u32);
    let predict = args.predict_ms / 1000.0;

    // The render loop can block for good inside eglSwapBuffers when the glasses' display goes away
    // under it; then neither a stop request nor the overlay's close is ever seen. A watchdog puts the
    // glasses back and ends the process if the loop stalls or doesn't stop when asked.
    let beat = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    {
        let (beat, done, c, imu_c) = (beat.clone(), done.clone(), control.clone(), imu_connected.clone());
        std::thread::Builder::new()
            .name("xr.watchdog".into())
            .spawn(move || {
                let mut stop_asked: Option<f64> = None;
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if done.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = now_s();
                    if !RUNNING.load(Ordering::Relaxed) {
                        stop_asked.get_or_insert(now);
                    }
                    let last = beat.load(Ordering::Relaxed) as f64 / 1000.0;
                    let glasses_gone = !c.connected() && !imu_c.load(Ordering::Acquire);
                    let why = if stop_asked.is_some_and(|t| now - t > 4.0) {
                        Some(("the picture didn't stop within 4 s of being asked".to_string(), false))
                    } else if last > 0.0 && now - last > 5.0 {
                        if glasses_gone {
                            Some(("the glasses disconnected (render loop stalled)".to_string(), true))
                        } else {
                            Some((format!("the picture stopped for {:.0} s (did the glasses' display go away?)", now - last), false))
                        }
                    } else {
                        None
                    };
                    if let Some((why, clean_disconnect)) = why {
                        eprintln!("{why}: restoring monitors and quitting");
                        if let Some(st) = load_state() {
                            restore(&c, &st, if clean_disconnect { Duration::ZERO } else { Duration::from_secs(3) });
                        }
                        ctl::remove();
                        if clean_disconnect {
                            status::remove();
                            std::process::exit(0);
                        }
                        status::set(&[("phase", json!("failed")), ("error", json!(why))]);
                        std::process::exit(1);
                    }
                }
            })
            .unwrap();
    }

    // However run() ends, the watchdog stands down (main puts the glasses back).
    struct StandDown(Arc<AtomicBool>);
    impl Drop for StandDown {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _stand_down = StandDown(done);
    let mut record_buf = Vec::with_capacity(r.width as usize * 4);
    let mut had_usb = control.connected() || imu_connected.load(Ordering::Acquire);
    let mut usb_lost_since: Option<Instant> = None;
    let mut loop_err: Option<anyhow::Error> = None;
    const USB_DISCONNECT_GRACE: Duration = Duration::from_secs(3);

    while RUNNING.load(Ordering::Relaxed) {
        beat.store((now_s() * 1000.0) as u64, Ordering::Relaxed);
        if let Some(why) = r.close_reason() {
            eprintln!("{why}; stopping");
            *disconnected = true;
            break;
        }
        // Fallback disconnect detection when DRM HPD is slow or missed: both control & IMU USB links down.
        let usb_up = control.connected() || imu_connected.load(Ordering::Acquire);
        if usb_up {
            had_usb = true;
            usb_lost_since = None;
        } else if had_usb {
            let since = *usb_lost_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= USB_DISCONNECT_GRACE {
                eprintln!("lost connection to the glasses; stopping");
                *disconnected = true;
                break;
            }
        }
        if RECENTER.swap(false, Ordering::Relaxed) {
            tracker.recenter();
            eprintln!("recentered");
        }
        if LEVEL.swap(false, Ordering::Relaxed) {
            // Ahead and level from where you look now: the heading recentred, the screens moved up
            // or down to your eyes' height. The head poses themselves stay as they are.
            let pitch = gaze(tracker.latest().0).1;
            tracker.recenter();
            desk.level_at(pitch);
            eprintln!("levelled ({pitch:.1}°)");
        }
        // Host render goes on once frames carry their records (as the Mac app: after 2 s).
        if !engaged && started.elapsed() > Duration::from_secs(2) {
            engaged = true;
            scene_retry_at = Instant::now();
            state["host_render"] = json!(true);
            if buttons {
                state["netlog"] = json!(true);
            }
            save_state(state);
            let _ = poses.set(control::Conn::start("poses", true));
            let (hb, hb_run) = (control.clone(), running.clone());
            std::thread::Builder::new()
                .name("xr.heartbeat".into())
                .spawn(move || {
                    while hb_run.load(Ordering::Relaxed) && RUNNING.load(Ordering::Relaxed) {
                        hb.send(&hostrender::heartbeat(monotonic_ns()));
                        std::thread::sleep(Duration::from_millis(50));
                    }
                })
                .unwrap();
            let c = control.clone();
            std::thread::spawn(move || {
                if buttons {
                    match c.set(netlog::COMMAND, 1) {
                        Some(control::Response::Status(0)) => eprintln!("the glasses' log is on: buttons work"),
                        r => {
                            eprintln!("the glasses' log didn't turn on ({r:?}): buttons won't work");
                            status::set(&[("buttons", json!(false)), ("buttons_off", json!("the glasses' log didn't turn on"))]);
                        }
                    }
                }
                match c.set(hostrender::SCENE_MODE, 1) {
                    Some(control::Response::Status(s)) if s != 0 => {
                        eprintln!("the glasses refused host render: status {s}");
                        status::set(&[("phase", json!("running")), ("error", json!(format!("the glasses refused host render (status {s})")))]);
                    }
                    None => {
                        eprintln!("the glasses didn't answer the host render request");
                        status::set(&[("phase", json!("running")), ("error", json!("the glasses didn't answer the host render request"))]);
                    }
                    _ => {
                        c.send(&hostrender::late_warp_message());
                        eprintln!("host render on: scene mode 1, glasses mode LSR");
                        status::set(&[("phase", json!("running")), ("host_render", json!(true))]);
                    }
                }
            });
            // The remembered levels, so what the menu shows is what the glasses have.
            let _ = settings_tx.send(SettingJob::Glasses(BRIGHTNESS, menu.brightness));
            let _ = settings_tx.send(SettingJob::Glasses(TINT, menu.tint));
        }

        // Omarchy puts workspaces back on their own monitors when a monitor comes or goes; in glasses mode
        // they belong on the twins. Once things settle (0.8 s after the last such event), move them over.
        if let (Some(ev), Some(plan)) = (&hypr_events, state.get("takeover")) {
            while let Ok((name, _)) = ev.try_recv() {
                if name.starts_with("monitoradded") || name.starts_with("monitorremoved") || name == "moveworkspace" || name == "moveworkspacev2" {
                    reassert_at = Some(Instant::now() + Duration::from_millis(800));
                }
            }
            if reassert_at.is_some_and(|t| Instant::now() > t) {
                reassert_at = None;
                match takeover::move_over(plan) {
                    Ok(0) => {}
                    Ok(n) => eprintln!("moved {n} workspace(s) back into the glasses"),
                    Err(e) => eprintln!("couldn't move workspaces back into the glasses: {e:#}"),
                }
            }
        }

        if let Some(rq) = &requests {
            while let Ok(req) = rq.try_recv() {
                answer(req, &mut desk, &mut rec, &mut r, None);
            }
        }

        // Button presses from the glasses' log.
        while let Ok(ev) = events.try_recv() {
            match ev {
                netlog::Event::Key { key, event } => {
                    let (q, _) = tracker.latest();
                    let mut levels_changed = false;
                    for a in menu.key(key, event, gaze(q)) {
                        match a {
                            menu::Action::SetBrightness(b) => {
                                let _ = settings_tx.send(SettingJob::Glasses(BRIGHTNESS, b));
                                levels_changed = true;
                            }
                            menu::Action::SetTint(t) => {
                                let _ = settings_tx.send(SettingJob::Glasses(TINT, t));
                                levels_changed = true;
                            }
                            menu::Action::Recenter => {
                                tracker.recenter();
                                eprintln!("recentered (main button)");
                            }
                        }
                    }
                    if levels_changed {
                        let _ = settings_tx.send(SettingJob::SaveLevels(menu.brightness, menu.tint));
                        status::set(&[("brightness", json!(menu.brightness)), ("tint", json!(menu.tint))]);
                    }
                }
                netlog::Event::Held(h, line) => {
                    if held != Some(h) {
                        held = Some(h);
                        status::set(&[("held", json!(h))]);
                        if h && scene_retries > 0 {
                            eprintln!("host render took after asking again {scene_retries} time(s)");
                        }
                        if h {
                            eprintln!("the glasses are holding the picture (scene 1, our tracker)");
                        } else {
                            eprintln!("the glasses are NOT holding the picture: {line}");
                        }
                    }
                    if !h && engaged && scene_retries < SCENE_RETRIES && scene_retry_at.elapsed() > Duration::from_secs(8) {
                        scene_retries += 1;
                        scene_retry_at = Instant::now();
                        eprintln!("host render didn't take; asking again ({scene_retries}/{SCENE_RETRIES})");
                        let c = control.clone();
                        std::thread::spawn(move || {
                            c.transact(hostrender::SCENE_MODE, &control::action_body(), Duration::from_secs(3));
                            std::thread::sleep(Duration::from_millis(500));
                            if let Some(control::Response::Status(0)) = c.set(hostrender::SCENE_MODE, 1) {
                                c.send(&hostrender::late_warp_message());
                            }
                        });
                    }
                }
            }
        }

        // Leased: until the last frame is on screen (its flip event), so the pose is taken just after a
        // vblank. Layer: nothing (the swap waited).
        if let Err(e) = r.wait_frame() {
            if r.closed() || (!control.connected() && !imu_connected.load(Ordering::Acquire)) {
                eprintln!("{e:#}; stopping");
                *disconnected = true;
            } else {
                loop_err = Some(e);
            }
            break;
        }
        // Late latch: the freshest pose, predicted a little ahead; the record names our pose stream only
        // while it is fed (else "no turn" and identity).
        let head = tracker.predicted(now_s() + predict);
        let named = poses.get().is_some_and(|p| p.fed());
        let q = if named { quat4(head) } else { [0.0, 0.0, 0.0, 1.0] };
        let has_record = hostrender::record_row_into(q, tan.0 as f32, tan.1 as f32, r.frame, named, r.width as usize, &mut record_buf);
        let record = has_record.then_some(record_buf.as_slice());
        let check = r.frame == 10;
        // Always drawn from our pose (as the Mac app); without the stream the glasses show it as drawn.
        desk.tick(head);
        let scene = desk.scene(menu_sprite(&mut menu));
        match r.draw(&scene, head, tan, record, check) {
            Ok(Some(px)) => {
                let got: Vec<u8> = px.chunks(4).map(|p| (p[0] > 127) as u8).collect();
                let ok = hostrender::decode(&got).is_some() && record.is_some_and(|rec| rec.chunks(4).map(|p| (p[0] > 127) as u8).eq(got.iter().copied()));
                eprintln!("frame record check: {}", if ok { "decodes exactly" } else { "FAILED: the glasses can't read it" });
            }
            Ok(None) => {}
            Err(e) => {
                if r.closed() || (!control.connected() && !imu_connected.load(Ordering::Acquire)) {
                    eprintln!("{e:#}; stopping");
                    *disconnected = true;
                } else {
                    loop_err = Some(e);
                }
                break;
            }
        }
        rec.frame(&mut r, &scene, head, tan, monotonic_ns());

        let status_dt = status_at.elapsed();
        if status_dt > Duration::from_secs(2) {
            let secs = status_dt.as_secs_f64();
            let mut fields = vec![("fps", json!(((r.frame - frames_at_status) as f64 / secs).round()))];
            if let Some(p) = poses.get() {
                let sent_now = p.sent.load(Ordering::Relaxed);
                fields.push(("poses_per_s", json!((sent_now.wrapping_sub(poses_at_status) as f64 / secs).round())));
                poses_at_status = sent_now;
            }
            status::set(&fields);
            status_at = Instant::now();
            frames_at_status = r.frame;
        }
        let stats_dt = stats_at.elapsed();
        if stats_dt > Duration::from_secs(5) {
            let secs = stats_dt.as_secs_f64();
            let fps = (r.frame - frames_at_stats) as f64 / secs;
            let (samples, measured, bias) = tracker.stats();
            let mut line = format!("{fps:.0} fps, {samples} IMU samples, gyro bias {} ({:.3} {:.3} {:.3} °/s)", if measured { "measured" } else { "not yet measured" }, bias.x, bias.y, bias.z);
            if let Some(p) = poses.get() {
                let total = p.sent.load(Ordering::Relaxed);
                let sent = total.wrapping_sub(poses_at_stats);
                poses_at_stats = total;
                let dropped = p.dropped.swap(0, Ordering::Relaxed);
                line += &format!(", {:.0} poses/s ({dropped} not sent)", sent as f64 / secs);
            }
            let caps: Vec<String> = desk.space.items.iter().filter(|i| i.live()).map(|i| i.display.clone()).collect();
            eprintln!("{line}; showing {}", caps.join(", "));
            stats_at = Instant::now();
            frames_at_stats = r.frame;
        }
    }
    // Render loop exited cleanly: stand down the watchdog BEFORE finalizing recordings or restoring.
    drop(_stand_down);
    running.store(false, Ordering::Relaxed);
    if let Some(p) = poses.get() {
        p.stop();
    }
    rec.finish(&mut r);
    desk.shutdown();
    // Leased, the glasses lose their picture (and then their network) when the lease goes: so
    // they're put back while it still shows, and only then let go.
    if leased_mode {
        let wait = if *disconnected { Duration::ZERO } else { Duration::from_secs(3) };
        restore(control, state, wait);
        *restored = true;
    }
    drop(r);
    match loop_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Without glasses: draws on `output` with the head swaying ±15° (captures, layout, rendering and the
/// frame record checked; nothing is sent anywhere).
fn preview(args: &Args, output: &str) -> Result<()> {
    load_plugin(); // before any monitor is changed (see glasses_main)
    let running = Arc::new(AtomicBool::new(true));
    // With --takeover: glasses mode as for real, with `output` standing in for the glasses.
    let plan = if args.takeover_preview {
        let monitors = hypr::monitors()?;
        let plan = takeover::plan(&monitors, output)?;
        save_state(&json!({ "takeover": plan }));
        takeover::engage(&plan)?;
        cover::start(takeover::real_monitors(&monitors, output).into_iter().map(|m| (m.name, m.scale)).collect())?;
        Some(plan)
    } else {
        if !args.lit {
            let real: Vec<String> = takeover::real_monitors(&hypr::monitors()?, output).into_iter().map(|m| m.name).collect();
            if let Err(e) = dark::start(real) {
                eprintln!("the monitors stay lit: {e:#}");
            }
        }
        None
    };
    let result = preview_draw(args, output, &running);
    dark::stop();
    ctl::remove();
    running.store(false, Ordering::Relaxed);
    if let Some(plan) = plan {
        cover::stop();
        takeover::release(&plan);
        let _ = std::fs::remove_file(state_path());
    }
    result
}

fn preview_draw(args: &Args, output: &str, running: &Arc<AtomicBool>) -> Result<()> {
    let monitors: Vec<_> = hypr::monitors()?.into_iter().filter(|m| m.name != output).collect();
    let mut desk = desk::Desk::new(&monitors, args.center.as_deref(), args.width_deg, output)?;
    desk.start(running.clone());
    let requests = ctl::serve().map_err(|e| eprintln!("no control socket ({e:#})")).ok();
    let mut r = render::Renderer::new(output)?;
    let mut rec = start_recording(args, &r);
    let mut menu = menu::Menu::new(4, 1);
    let tan = (hostrender::DEFAULT_TAN_X, hostrender::DEFAULT_TAN_X * 1200.0 / 1920.0);
    // XR_WARP_LOOK="yaw pitch": hold the head turned there (to look at a part of the space).
    let look: Option<(f64, f64)> = std::env::var("XR_WARP_LOOK").ok().and_then(|v| {
        let mut it = v.split_whitespace().filter_map(|x| x.parse().ok());
        Some((it.next()?, it.next()?))
    });
    let mut looked: Option<(f64, f64)> = None;
    let mut record_buf = Vec::with_capacity(r.width as usize * 4);
    while RUNNING.load(Ordering::Relaxed) && !r.closed() {
        let t = now_s();
        // Trying glasses mode on a monitor: hold still, no simulated presses. Else sway ±15° and press.
        let still = args.takeover_preview;
        if let Some(rq) = &requests {
            while let Ok(req) = rq.try_recv() {
                answer(req, &mut desk, &mut rec, &mut r, Some(&mut looked));
            }
        }
        let head = if let Some((y, p)) = looked.or(look) {
            DQuat::from_axis_angle(glam::DVec3::Y, (-y).to_radians()) * DQuat::from_axis_angle(glam::DVec3::X, p.to_radians())
        } else if still {
            DQuat::IDENTITY
        } else {
            DQuat::from_axis_angle(glam::DVec3::Y, (15f64).to_radians() * (t * 0.5).sin())
        };
        if LEVEL.swap(false, Ordering::Relaxed) {
            desk.level_at(gaze(head).1);
        }
        // Every 5 s a simulated brightness press (opens the menu where the head points), then one step up.
        if !still && look.is_none() && looked.is_none() && matches!(r.frame % 300, 60 | 120) {
            menu.key(menu::KEY_UP, menu::CLICK, gaze(head));
        }
        desk.tick(head);
        let scene = desk.scene(menu_sprite(&mut menu));
        let has_record = hostrender::record_row_into(quat4(head), tan.0 as f32, tan.1 as f32, r.frame, true, r.width as usize, &mut record_buf);
        let record = has_record.then_some(record_buf.as_slice());
        if let Some(px) = r.draw(&scene, head, tan, record, r.frame % 120 == 10)? {
            let got: Vec<u8> = px.chunks(4).map(|p| (p[0] > 127) as u8).collect();
            eprintln!("frame {}: record {}; {} items", r.frame, if hostrender::decode(&got).is_some() { "decodes" } else { "does NOT decode" }, scene.items.len());
        }
        rec.frame(&mut r, &scene, head, tan, monotonic_ns());
    }
    rec.finish(&mut r);
    desk.shutdown();
    Ok(())
}

/// The run's recording session, recording from the start with `--record`.
fn start_recording(args: &Args, r: &render::Renderer) -> record::Session {
    let mut rec = record::Session::new(args.record_opts.clone());
    if args.record {
        if let Err(e) = rec.start(None, None, (r.width, r.height)) {
            eprintln!("[record] not recording: {e:#}");
        }
    }
    rec
}

fn quat4(q: DQuat) -> hostrender::Quat4 {
    [q.x as f32, q.y as f32, q.z as f32, q.w as f32]
}
