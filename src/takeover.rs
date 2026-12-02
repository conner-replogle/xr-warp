//! Glasses mode: everything moves into the glasses and the real monitors go dark.
//!
//! Each real monitor gets a headless twin `XR-<name>` of the same mode and scale, placed far to the right
//! of the real layout (not touching it, so the cursor can't wander back) with the monitors' relative
//! positions kept. Every workspace moves from its monitor to the twin, each twin shows what its monitor
//! showed, and the cursor goes to the twin of the monitor you were on. xr-warp then shows the twins in the
//! glasses, and `cover` blacks out the real monitors.
//!
//! The plan (what was where) is saved before anything moves, so a run that dies is undone from it.

use crate::hypr::{self, Monitor};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const TWIN_PREFIX: &str = "XR-";
/// Space between the real layout and the twins, logical pixels.
const GAP: i32 = 4000;

pub fn twin_name(real: &str) -> String {
    format!("{TWIN_PREFIX}{real}")
}

pub fn is_twin(name: &str) -> bool {
    name.starts_with(TWIN_PREFIX)
}

/// The real monitors that go dark: on, not the glasses (or `keep`), not ours.
pub fn real_monitors(monitors: &[Monitor], keep: &str) -> Vec<Monitor> {
    monitors.iter().filter(|m| !m.disabled && !m.is_glasses() && m.name != keep && !is_twin(&m.name)).cloned().collect()
}

/// What engage will do; saved before it does it.
pub fn plan(monitors: &[Monitor], keep: &str) -> Result<Value> {
    let real = real_monitors(monitors, keep);
    anyhow::ensure!(!real.is_empty(), "no monitors to take into the glasses");
    let right = monitors.iter().filter(|m| !m.disabled).map(|m| m.x + m.logical_size().0.ceil() as i32).max().unwrap_or(0);
    let left = real.iter().map(|m| m.x).min().unwrap_or(0);
    let ox = right + GAP - left;
    let active = hypr::active_workspaces()?;
    let workspaces = hypr::workspaces()?;
    let focused = real.iter().find(|m| m.focused).unwrap_or(&real[0]).name.clone();
    let twins: Vec<Value> = real
        .iter()
        .map(|m| {
            json!({
                "real": m.name,
                "twin": twin_name(&m.name),
                "mode": format!("{}x{}@60", m.width, m.height),
                "scale": m.scale,
                "x": m.x + ox,
                "y": m.y,
                "shown": active.get(&m.name),
            })
        })
        .collect();
    let moved: Vec<Value> = workspaces
        .iter()
        .filter(|w| w.id > 0 && real.iter().any(|m| m.name == w.monitor))
        .map(|w| json!({ "id": w.id, "from": w.monitor }))
        .collect();
    Ok(json!({ "twins": twins, "moved": moved, "focused": focused }))
}

/// Carries out `plan`.
pub fn engage(plan: &Value) -> Result<()> {
    let twins = plan["twins"].as_array().context("plan without twins")?;
    for t in twins {
        let (name, mode) = (t["twin"].as_str().unwrap_or_default(), t["mode"].as_str().unwrap_or_default());
        hypr::create_headless(name, mode, t["scale"].as_f64().unwrap_or(1.0), t["x"].as_i64().unwrap_or(0) as i32, t["y"].as_i64().unwrap_or(0) as i32)?;
    }
    move_over(plan)?;
    // Each twin shows what its monitor showed; the focused one last, so focus ends there.
    let focused = plan["focused"].as_str().unwrap_or_default();
    let mut order: Vec<&Value> = twins.iter().collect();
    order.sort_by_key(|t| t["real"].as_str() == Some(focused));
    for t in order {
        if let Some(id) = t["shown"].as_i64() {
            let _ = hypr::show_workspace(id);
        }
    }
    if let Some(m) = hypr::monitors()?.into_iter().find(|m| m.name == twin_name(focused)) {
        let (w, h) = m.logical_size();
        let _ = hypr::warp_cursor(m.x + w as i32 / 2, m.y + h as i32 / 2);
    }
    Ok(())
}

/// Moves every planned workspace that isn't on its twin there. Also after Omarchy re-homes workspaces
/// (it does when a monitor comes or goes).
pub fn move_over(plan: &Value) -> Result<usize> {
    let now: HashMap<i64, String> = hypr::workspaces()?.into_iter().map(|w| (w.id, w.monitor)).collect();
    let mut n = 0;
    for w in plan["moved"].as_array().into_iter().flatten() {
        let (Some(id), Some(from)) = (w["id"].as_i64(), w["from"].as_str()) else { continue };
        let twin = twin_name(from);
        if now.get(&id).is_some_and(|m| *m != twin) {
            hypr::move_workspace(id, &twin)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Undoes `plan`: workspaces home, each monitor showing what it showed, the twins gone, the cursor back.
pub fn release(plan: &Value) {
    let monitors = hypr::monitors().unwrap_or_default();
    let present = |name: &str| monitors.iter().any(|m| m.name == name && !m.disabled);
    let fallback = monitors.iter().find(|m| !m.disabled && !is_twin(&m.name)).map(|m| m.name.clone());
    // Everything on a twin goes home: the planned workspaces and any made there since.
    let mut home: HashMap<String, String> = HashMap::new();
    for t in plan["twins"].as_array().into_iter().flatten() {
        if let (Some(real), Some(twin)) = (t["real"].as_str(), t["twin"].as_str()) {
            home.insert(twin.to_string(), real.to_string());
        }
    }
    for w in hypr::workspaces().unwrap_or_default() {
        let Some(real) = home.get(&w.monitor) else { continue };
        let target = if present(real) { Some(real.clone()) } else { fallback.clone() };
        if let Some(target) = target {
            if let Err(e) = hypr::move_workspace(w.id, &target) {
                eprintln!("[takeover] couldn't move workspace {} back to {target}: {e:#}", w.id);
            }
        }
    }
    let focused = plan["focused"].as_str().unwrap_or_default();
    let mut twins: Vec<&Value> = plan["twins"].as_array().into_iter().flatten().collect();
    twins.sort_by_key(|t| t["real"].as_str() == Some(focused));
    for t in &twins {
        if let Some(id) = t["shown"].as_i64() {
            let _ = hypr::show_workspace(id);
        }
    }
    for t in &twins {
        if let Some(twin) = t["twin"].as_str() {
            if monitors.iter().any(|m| m.name == twin) {
                let _ = hypr::remove_output(twin);
            }
        }
    }
    if let Some(m) = hypr::monitors().unwrap_or_default().into_iter().find(|m| m.name == focused) {
        let (w, h) = m.logical_size();
        let _ = hypr::warp_cursor(m.x + w as i32 / 2, m.y + h as i32 / 2);
    }
}
