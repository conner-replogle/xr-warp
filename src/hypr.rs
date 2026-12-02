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
