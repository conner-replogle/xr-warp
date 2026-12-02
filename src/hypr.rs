//! Hyprland: which instance is the user's, its monitors, and the glasses' mode (through `hyprctl`).

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::process::Command;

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
        self.modes.iter().any(|m| m.starts_with(&format!("{w}x{h}@{hz}.")))
    }
    pub fn mode_string(&self) -> String {
        format!("{}x{}@{}", self.width, self.height, self.refresh.round())
    }
}

/// Points this process at the user's Hyprland (and its Wayland socket) when not run from inside it:
/// the instance that has the glasses, else one with a real monitor.
pub fn pick_instance() -> Result<()> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return Ok(());
    }
    let dir = format!("{}/hypr", std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() })));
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

fn hyprctl(sig: Option<&str>, args: &[&str]) -> Result<String> {
    let mut c = Command::new("hyprctl");
    if let Some(s) = sig {
        c.env("HYPRLAND_INSTANCE_SIGNATURE", s);
    }
    let out = c.args(args).output().context("running hyprctl")?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn monitors_of(sig: &str) -> Result<Vec<Monitor>> {
    parse_monitors(&hyprctl(Some(sig), &["-j", "monitors", "all"])?)
}

pub fn monitors() -> Result<Vec<Monitor>> {
    parse_monitors(&hyprctl(None, &["-j", "monitors", "all"])?)
}

fn parse_monitors(json: &str) -> Result<Vec<Monitor>> {
    let v: Value = serde_json::from_str(json).context("hyprctl monitors output")?;
    let arr = v.as_array().context("hyprctl monitors: not a list")?;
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

/// Turns a monitor off.
pub fn disable(m: &Monitor) -> Result<()> {
    eval(&format!(r#"hl.monitor({{ output = "{}", disabled = true }})"#, m.name))
}

fn eval(lua: &str) -> Result<()> {
    let out = Command::new("hyprctl").args(["eval", lua]).output().context("hyprctl eval")?;
    if !out.status.success() {
        bail!("hyprctl eval failed: {}", String::from_utf8_lossy(&out.stdout));
    }
    Ok(())
}

/// A headless monitor (`name`) at `mode`, `scale` and layout position (x, y).
pub fn create_headless(name: &str, mode: &str, scale: f64, x: i32, y: i32) -> Result<()> {
    if !monitors()?.iter().any(|m| m.name == name) {
        let out = hyprctl(None, &["output", "create", "headless", name])?;
        if !out.trim().eq_ignore_ascii_case("ok") {
            bail!("couldn't make the headless monitor {name}: {}", out.trim());
        }
    }
    eval(&format!(r#"hl.monitor({{ output = "{name}", disabled = false, mode = "{mode}", position = "{x}x{y}", scale = {scale} }})"#))
}

pub fn remove_output(name: &str) -> Result<()> {
    hyprctl(None, &["output", "remove", name])?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Workspace {
    pub id: i64,
    pub monitor: String,
}

pub fn workspaces() -> Result<Vec<Workspace>> {
    let v: Value = serde_json::from_str(&hyprctl(None, &["-j", "workspaces"])?).context("hyprctl workspaces output")?;
    Ok(v.as_array()
        .context("hyprctl workspaces: not a list")?
        .iter()
        .map(|w| Workspace {
            id: w["id"].as_i64().unwrap_or(0),
            monitor: w["monitor"].as_str().unwrap_or_default().into(),
        })
        .collect())
}

/// The workspace each monitor shows.
pub fn active_workspaces() -> Result<std::collections::HashMap<String, i64>> {
    let v: Value = serde_json::from_str(&hyprctl(None, &["-j", "monitors", "all"])?).context("hyprctl monitors output")?;
    Ok(v.as_array()
        .context("hyprctl monitors: not a list")?
        .iter()
        .filter_map(|m| Some((m["name"].as_str()?.to_string(), m["activeWorkspace"]["id"].as_i64()?)))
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
    use std::io::BufRead;
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").context("no HYPRLAND_INSTANCE_SIGNATURE")?;
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let sock = std::os::unix::net::UnixStream::connect(format!("{dir}/hypr/{sig}/.socket2.sock")).context("Hyprland's event socket")?;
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
