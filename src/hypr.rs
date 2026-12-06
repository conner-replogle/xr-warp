//! Hyprland: which instance is the user's, its monitors, and the glasses' mode (directly over
//! Hyprland's Unix sockets — no `hyprctl` subprocess spawns).

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const IPC_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug)]
pub struct Monitor {
    pub name: String,
    pub description: String,
    /// Mode in pixels.
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
    pub scale: f64,
    /// Layout position, logical pixels.
    pub x: i32,
    pub y: i32,
    pub transform: i64,
    pub disabled: bool,
    pub focused: bool,
    pub active_workspace: i64,
    pub modes: Vec<String>,
}

impl Monitor {
    pub fn is_glasses(&self) -> bool {
        self.description.contains("XREAL")
    }
    /// Size in the layout (logical pixels), rotation and scale applied.
    pub fn logical_size(&self) -> (f64, f64) {
        let (w, h) = (self.width as f64 / self.scale, self.height as f64 / self.scale);
        if self.transform % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }
    pub fn runs(&self, w: u32, h: u32, hz: f64) -> bool {
        self.width == w && self.height == h && (self.refresh - hz).abs() < 1.0 && (self.scale - 1.0).abs() < 1e-3
    }
    pub fn offers(&self, w: u32, h: u32, hz: u32) -> bool {
        let prefix = format!("{w}x{h}@{hz}.");
        self.modes.iter().any(|m| m.starts_with(&prefix))
    }
    pub fn mode_string(&self) -> String {
        format!("{}x{}@{}", self.width, self.height, self.refresh.round())
    }
}

fn runtime_hypr_dir() -> String {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    format!("{base}/hypr")
}

fn socket_path(sig: Option<&str>, file: &str) -> Result<String> {
    let dir = runtime_hypr_dir();
    match sig {
        Some(s) => Ok(format!("{dir}/{s}/{file}")),
        None => {
            let s = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").context("no HYPRLAND_INSTANCE_SIGNATURE")?;
            Ok(format!("{dir}/{s}/{file}"))
        }
    }
}

/// Points this process at the user's Hyprland (and its Wayland socket) when not run from inside it:
/// the instance that has the glasses, else one with a real monitor.
pub fn pick_instance() -> Result<()> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return Ok(());
    }
    let dir = runtime_hypr_dir();
    let mut best: Option<(i32, String, String)> = None;
    for e in std::fs::read_dir(&dir).with_context(|| format!("no Hyprland instances in {dir}"))? {
        let sig = e?.file_name().to_string_lossy().to_string();
        let Ok(lock) = std::fs::read_to_string(format!("{dir}/{sig}/hyprland.lock")) else { continue };
        let Some(socket) = lock.lines().nth(1).map(str::to_string) else { continue };
        let Ok(mons) = monitors_of(&sig) else { continue };
        let score = if mons.iter().any(|m| m.is_glasses()) {
            2
        } else if mons.iter().any(|m| !m.description.trim().is_empty()) {
            1
        } else {
            0
        };
        if best.as_ref().is_none_or(|b| score > b.0) {
            best = Some((score, sig, socket));
        }
    }
    let Some((_, sig, socket)) = best else { bail!("no running Hyprland found") };
    std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", &sig);
    std::env::set_var("WAYLAND_DISPLAY", &socket);
    Ok(())
}

fn request_for(sig: Option<&str>, cmd: &str) -> Result<String> {
    let path = socket_path(sig, ".socket.sock")?;
    let mut s = UnixStream::connect(&path).with_context(|| format!("Hyprland's socket ({path})"))?;
    let _ = s.set_read_timeout(Some(IPC_TIMEOUT));
    let _ = s.set_write_timeout(Some(IPC_TIMEOUT));
    s.write_all(cmd.as_bytes())?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    Ok(out)
}

fn monitors_of(sig: &str) -> Result<Vec<Monitor>> {
    parse_monitors(&request_for(Some(sig), "j/monitors all")?)
}

pub fn monitors() -> Result<Vec<Monitor>> {
    parse_monitors(&request("j/monitors all")?)
}

fn parse_monitors(json: &str) -> Result<Vec<Monitor>> {
    let v: Value = serde_json::from_str(json).context("monitors output")?;
    let arr = v.as_array().context("monitors: not a list")?;
    Ok(arr
        .iter()
        .map(|m| Monitor {
            name: m["name"].as_str().unwrap_or_default().into(),
            description: m["description"].as_str().unwrap_or_default().into(),
            width: m["width"].as_u64().unwrap_or(0) as u32,
            height: m["height"].as_u64().unwrap_or(0) as u32,
            refresh: m["refreshRate"].as_f64().unwrap_or(0.0),
            scale: m["scale"].as_f64().unwrap_or(1.0),
            x: m["x"].as_i64().unwrap_or(0) as i32,
            y: m["y"].as_i64().unwrap_or(0) as i32,
            transform: m["transform"].as_i64().unwrap_or(0),
            disabled: m["disabled"].as_bool().unwrap_or(false),
            focused: m["focused"].as_bool().unwrap_or(false),
            active_workspace: m["activeWorkspace"]["id"].as_i64().unwrap_or(0),
            modes: m["availableModes"].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default(),
        })
        .collect())
}

pub fn glasses() -> Result<Option<Monitor>> {
    Ok(monitors()?.into_iter().find(|m| m.is_glasses()))
}

/// Turns a monitor on at `mode`, scale 1, where it is (right of the others if it was off), through
/// Hyprland 0.56's Lua config API (as xreal-spatial-desk).
pub fn set_mode(m: &Monitor, mode: &str) -> Result<()> {
    let position = if m.disabled || m.x < 0 { "auto-right".to_string() } else { format!("{}x{}", m.x, m.y) };
    eval(&format!(r#"hl.monitor({{ output = "{}", disabled = false, mode = "{}", position = "{}", scale = 1 }})"#, m.name, mode, position))
}

/// Turns a monitor on at `mode`, scale 1, at layout `position` ("XxY").
pub fn set_mode_at(m: &Monitor, mode: &str, position: &str) -> Result<()> {
    eval(&format!(r#"hl.monitor({{ output = "{}", disabled = false, mode = "{}", position = "{}", scale = 1 }})"#, m.name, mode, position))
}

/// Turns a monitor off.
pub fn disable(m: &Monitor) -> Result<()> {
    eval(&format!(r#"hl.monitor({{ output = "{}", disabled = true }})"#, m.name))
}

/// Runs Lua in Hyprland (its socket's `eval`, as `hyprctl eval`).
pub fn eval(lua: &str) -> Result<()> {
    let out = request(&format!("eval {lua}"))?;
    if !out.trim().eq_ignore_ascii_case("ok") && !out.trim().is_empty() {
        bail!("Hyprland: {}", out.trim());
    }
    Ok(())
}

/// A headless monitor (`name`) at `mode`, `scale` and layout position (x, y).
pub fn create_headless(name: &str, mode: &str, scale: f64, x: i32, y: i32) -> Result<()> {
    if !monitors()?.iter().any(|m| m.name == name) {
        let out = request(&format!("output create headless {name}"))?;
        if !out.trim().eq_ignore_ascii_case("ok") {
            bail!("couldn't make the headless monitor {name}: {}", out.trim());
        }
    }
    eval(&format!(r#"hl.monitor({{ output = "{name}", disabled = false, mode = "{mode}", position = "{x}x{y}", scale = {scale} }})"#))
}

pub fn remove_output(name: &str) -> Result<()> {
    let _ = request(&format!("output remove {name}"))?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Workspace {
    pub id: i64,
    pub monitor: String,
}

pub fn workspaces() -> Result<Vec<Workspace>> {
    let v: Value = serde_json::from_str(&request("j/workspaces")?).context("workspaces output")?;
    Ok(v.as_array()
        .context("workspaces: not a list")?
        .iter()
        .map(|w| Workspace {
            id: w["id"].as_i64().unwrap_or(0),
            monitor: w["monitor"].as_str().unwrap_or_default().into(),
        })
        .collect())
}

pub fn move_workspace(id: i64, monitor: &str) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.workspace.move({{ workspace = "{id}", monitor = "{monitor}" }}))"#))
}

/// Shows workspace `id` (on whichever monitor it is).
pub fn show_workspace(id: i64) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.focus({{ workspace = "{id}" }}))"#))
}

pub fn warp_cursor(x: i32, y: i32) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.cursor.move({{ x = {x}, y = {y} }}))"#))
}

/// Hyprland's event socket (`.socket2.sock`): one `(event, data)` per line, on a thread, until the
/// receiver goes away.
pub fn events() -> Result<std::sync::mpsc::Receiver<(String, String)>> {
    let path = socket_path(None, ".socket2.sock")?;
    let sock = UnixStream::connect(&path).with_context(|| format!("Hyprland's event socket ({path})"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("xr.hypr-events".into()).spawn(move || {
        for line in std::io::BufReader::new(sock).lines().map_while(Result::ok) {
            if let Some((ev, data)) = line.split_once(">>") {
                if tx.send((ev.to_string(), data.to_string())).is_err() {
                    break;
                }
            }
        }
    })?;
    Ok(rx)
}

/// One request on Hyprland's command socket (`.socket.sock`), as `hyprctl` sends it ("j/clients"),
/// without starting a process.
pub fn request(cmd: &str) -> Result<String> {
    request_for(None, cmd)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Client {
    pub address: String,
    pub monitor: String,
    pub workspace: i64,
    /// Its workspace's name (`special:xrspace` for one in the space).
    pub workspace_name: String,
    /// Its stable id: the identifier of its ext-foreign-toplevel handle.
    pub stable_id: String,
    /// Layout position and size, logical pixels.
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub floating: bool,
    pub class: String,
    pub title: String,
    /// 0: focused now, 1: the one before, …
    pub focus_history: i64,
    /// Hyprland's own fullscreen state (0 none, 1 maximized, 2 fullscreen).
    pub fullscreen: i64,
}

fn parse_clients(json: &str, ids: &HashMap<i64, &str>) -> Result<Vec<Client>> {
    let v: Value = serde_json::from_str(json).context("clients")?;
    Ok(v.as_array()
        .context("clients: not a list")?
        .iter()
        .filter(|c| c["mapped"].as_bool().unwrap_or(true) && !c["hidden"].as_bool().unwrap_or(false))
        .map(|c| Client {
            address: c["address"].as_str().unwrap_or_default().into(),
            monitor: c["monitor"].as_i64().and_then(|i| ids.get(&i).copied()).unwrap_or_default().into(),
            workspace: c["workspace"]["id"].as_i64().unwrap_or(0),
            workspace_name: c["workspace"]["name"].as_str().unwrap_or_default().into(),
            stable_id: c["stableId"].as_str().unwrap_or_default().into(),
            x: c["at"][0].as_i64().unwrap_or(0) as i32,
            y: c["at"][1].as_i64().unwrap_or(0) as i32,
            w: c["size"][0].as_i64().unwrap_or(0) as i32,
            h: c["size"][1].as_i64().unwrap_or(0) as i32,
            floating: c["floating"].as_bool().unwrap_or(false),
            class: class_of(c),
            title: c["title"].as_str().unwrap_or_default().into(),
            focus_history: c["focusHistoryID"].as_i64().unwrap_or(99),
            fullscreen: c["fullscreen"].as_i64().unwrap_or(0),
        })
        .collect())
}

/// Clients mapped onto an already-queried monitor list (saves a duplicate `j/monitors` round-trip).
pub fn clients_with_monitors(monitors: &[Brief]) -> Result<Vec<Client>> {
    let ids: HashMap<i64, &str> = monitors.iter().map(|m| (m.id, m.name.as_str())).collect();
    parse_clients(&request("j/clients")?, &ids)
}

pub fn clients() -> Result<Vec<Client>> {
    let mons = brief_monitors()?;
    clients_with_monitors(&mons)
}

/// A window's class: its own, else the one it opened with, else its program's name (Chromium on
/// Wayland can have none at all).
fn class_of(c: &Value) -> String {
    for k in ["class", "initialClass"] {
        if let Some(s) = c[k].as_str().filter(|s| !s.is_empty()) {
            return s.into();
        }
    }
    c["pid"]
        .as_i64()
        .filter(|p| *p > 0)
        .and_then(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// A monitor as the socket gives it: name, layout rect (logical pixels), shown workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct Brief {
    pub id: i64,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub workspace: i64,
}

pub fn brief_monitors() -> Result<Vec<Brief>> {
    let v: Value = serde_json::from_str(&request("j/monitors")?).context("monitors")?;
    Ok(v.as_array()
        .context("monitors: not a list")?
        .iter()
        .map(|m| {
            let s = m["scale"].as_f64().unwrap_or(1.0).max(0.1);
            let (mut w, mut h) = (m["width"].as_f64().unwrap_or(0.0), m["height"].as_f64().unwrap_or(0.0));
            if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
                std::mem::swap(&mut w, &mut h);
            }
            Brief {
                id: m["id"].as_i64().unwrap_or(-1),
                name: m["name"].as_str().unwrap_or_default().into(),
                x: m["x"].as_i64().unwrap_or(0) as i32,
                y: m["y"].as_i64().unwrap_or(0) as i32,
                w: (w / s).round() as i32,
                h: (h / s).round() as i32,
                workspace: m["activeWorkspace"]["id"].as_i64().unwrap_or(0),
            }
        })
        .collect())
}

/// The active window's address.
pub fn active_window() -> Result<Option<String>> {
    let v: Value = serde_json::from_str(&request("j/activewindow")?).unwrap_or(Value::Null);
    Ok(v["address"].as_str().map(String::from))
}

/// The cursor, layout coordinates.
pub fn cursor() -> Result<(f64, f64)> {
    let v: Value = serde_json::from_str(&request("j/cursorpos")?).context("cursorpos")?;
    Ok((v["x"].as_f64().unwrap_or(0.0), v["y"].as_f64().unwrap_or(0.0)))
}

/// Hyprland's own fullscreen for a window (internal 2: it fills its output), the app not told
/// (client 0: a browser keeps its tabs). As xreal-spatial-desk's displays.
pub fn fullscreen(address: &str, on: bool) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = {}, client = 0, window = "address:{address}" }}))"#, if on { 2 } else { 0 }))
}

/// Floating (or tiled again).
pub fn float(address: &str, on: bool) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.window.float({{ action = "{}", window = "address:{address}" }}))"#, if on { "set" } else { "unset" }))
}

/// A command to the xrwarp plugin (`hypr-plugin`), through Hyprland's request socket; its answer.
pub fn plugin(cmd: &str) -> Result<String> {
    let out = request(&format!("xrwarp {cmd}"))?;
    if out.starts_with("err") || out.contains("unknown request") || out.contains("Unknown") {
        bail!("xrwarp plugin: {}", out.trim());
    }
    Ok(out)
}

/// Our Hyprland plugin loaded, at least protocol `min`: loaded now if it isn't (a new Hyprland
/// session doesn't have it), or reloaded if it's an older build. Where it's found: $XR_WARP_PLUGIN,
/// else `hypr-plugin/xrwarp.so` of the checkout this binary was built in. The plugin refuses to load
/// into a Hyprland it wasn't built for (rebuild it: `make -C hypr-plugin`).
pub fn ensure_plugin(min: u32) -> Result<String> {
    let protocol = |out: &str| out.split_whitespace().skip_while(|w| *w != "protocol").nth(1).and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    let now = plugin("ping").ok();
    if let Some(out) = &now {
        if protocol(out) >= min {
            return Ok(out.trim().to_string());
        }
    }
    let path = match std::env::var_os("XR_WARP_PLUGIN") {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let exe = std::env::current_exe()?.canonicalize()?;
            // target/release/xr-warp -> the checkout's hypr-plugin/xrwarp.so
            exe.ancestors().nth(3).map(|root| root.join("hypr-plugin/xrwarp.so")).context("no checkout around this binary")?
        }
    };
    if !path.exists() {
        bail!("no plugin at {} (build it: make -C hypr-plugin)", path.display());
    }
    let path = path.to_string_lossy().into_owned();
    if now.is_some() {
        eprintln!("[hypr] the xr-warp plugin loaded is too old: reloading it");
        let _ = request(&format!("plugin unload {path}"));
    }
    let out = request(&format!("plugin load {path}"))?;
    let ping = plugin("ping").with_context(|| format!("loading {path}: {}", out.trim()))?;
    if protocol(&ping) < min {
        bail!("the plugin at {path} is too old ({}): rebuild it (make -C hypr-plugin)", ping.trim());
    }
    eprintln!("[hypr] loaded the xr-warp plugin ({path})");
    Ok(ping.trim().to_string())
}

/// The plugin's stream socket (one command a line, no answers): for the pointer, ~1000 a second.
pub fn plugin_socket() -> Option<String> {
    socket_path(None, ".xrwarp.sock").ok()
}

pub fn move_window(address: &str, ws: i64) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.window.move({{ workspace = "{ws}", follow = false, window = "address:{address}" }}))"#))
}

/// Focuses a monitor (new windows open there), then puts the cursor at (x, y).
pub fn focus_monitor_at(name: &str, x: i32, y: i32) -> Result<()> {
    eval(&format!(r#"hl.dispatch(hl.dsp.focus({{ monitor = "{name}" }})) hl.dispatch(hl.dsp.cursor.move({{ x = {x}, y = {y} }}))"#))
}
