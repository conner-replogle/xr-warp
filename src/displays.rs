//! Displays of our own: virtual monitors (`XR-V-n`, headless outputs where windows tile with their
//! bar) and space windows living on `special:xrspace` (kept drawing by the Hyprland plugin and
//! captured individually).
//!
//! Everything here talks to Hyprland on a dedicated worker thread, so the 60 Hz render loop never
//! waits on compositor IPC.

use crate::hypr;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const WINDOW_PREFIX: &str = "XR-W-";
pub const STAGE: &str = "XR-STAGE";
pub const VIRTUAL_PREFIX: &str = "XR-V-";
/// Where windows in the space live: a special workspace, never shown on a monitor. The xrwarp
/// plugin keeps them drawing there (frame callbacks), and xr-warp captures each one on its own.
pub const SPACE_WS: &str = "special:xrspace";

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Opening,
    /// Open, showing workspace `ws`.
    Open { ws: i64 },
    Failed(String),
}

pub enum Op {
    /// Makes (or re-sizes) virtual monitor `name`.
    Open { name: String, px: (u32, u32), scale: f64, at: (i32, i32), bare: bool, window: Option<String> },
    /// New pixels, scale or place for an output.
    Update { name: String, px: (u32, u32), scale: f64, at: (i32, i32) },
    /// Its windows off (one that was its own to `home_ws` if not 0), the rest to `fallback_ws`; the
    /// output removed.
    Close { name: String, home: Option<(String, i64)>, fallback_ws: i64 },
    /// A monitor's twin taken out of the space: its workspaces onto output `to`, then it goes.
    Retire { name: String, to: String },
    /// A window into the space, sized (w, h) (points; x, y unused); `adopt`: it's new there (out of
    /// fullscreen, onto the space's workspace, floating, kept drawing).
    Place { address: String, rect: (i32, i32, i32, i32), adopt: bool },
    /// A window out of the space, tiled again on workspace `ws`.
    Unplace { address: String, ws: i64 },
    /// The app thinks it's fullscreen (a video fills the window), Hyprland keeps it a window.
    Windowed { address: String },
    /// Every window in the space back onto `fallback_ws`, and keepalive cleared.
    CloseSpace { fallback_ws: i64 },
    /// Move a stray window off the glasses' output onto `ws`.
    MoveWindow { address: String, ws: i64 },
}

#[derive(Clone)]
pub struct Displays {
    tx: Sender<Op>,
    pub states: Arc<Mutex<HashMap<String, State>>>,
}

impl Displays {
    pub fn start() -> Displays {
        let (tx, rx) = channel::<Op>();
        let states: Arc<Mutex<HashMap<String, State>>> = Default::default();
        let st = states.clone();
        std::thread::Builder::new()
            .name("xr.displays".into())
            .spawn(move || {
                while let Ok(op) = rx.recv() {
                    run(op, &st);
                }
            })
            .expect("spawning the displays thread");
        Displays { tx, states }
    }

    pub fn send(&self, op: Op) {
        if let Op::Open { name, .. } = &op {
            self.states.lock().unwrap().insert(name.clone(), State::Opening);
        }
        let _ = self.tx.send(op);
    }

    pub fn state(&self, name: &str) -> Option<State> {
        self.states.lock().unwrap().get(name).cloned()
    }
}

fn set(states: &Mutex<HashMap<String, State>>, name: &str, s: State) {
    states.lock().unwrap().insert(name.to_string(), s);
}

fn rule(name: &str, px: (u32, u32), scale: f64, at: (i32, i32)) -> anyhow::Result<()> {
    hypr::eval(&format!(r#"hl.monitor({{ output = "{name}", disabled = false, mode = "{}x{}@60", position = "{}x{}", scale = {scale:.4} }})"#, px.0, px.1, at.0, at.1))
}

/// No gaps, border or rounding on workspace `ws` (or back to normal); the rules kept in a Lua global.
pub fn bare_workspace(ws: i64, on: bool) {
    let lua = if on {
        format!(
            r#"XRWARP_WSRULES = XRWARP_WSRULES or {{}} local r = XRWARP_WSRULES[{ws}] if r then r:set_enabled(true) else XRWARP_WSRULES[{ws}] = hl.workspace_rule({{ workspace = "{ws}", gaps_in = 0, gaps_out = 0, no_border = true, no_rounding = true }}) end"#
        )
    } else {
        format!(r#"local r = XRWARP_WSRULES and XRWARP_WSRULES[{ws}] if r then r:set_enabled(false) end"#)
    };
    if let Err(e) = hypr::eval(&lua) {
        eprintln!("[displays] workspace {ws} rule: {e:#}");
    }
}

/// What a run that died left: windows in `special:xrspace` or on our outputs back onto the first real
/// monitor's workspace, our outputs gone, workspace rules off. Glasses mode's twins are
/// `takeover::release`'s, not this.
pub fn clean_up_leftovers() {
    let Ok(monitors) = hypr::brief_monitors() else { return };
    let ours: Vec<String> = monitors
        .iter()
        .filter(|m| m.name == STAGE || m.name.starts_with(WINDOW_PREFIX) || m.name.starts_with(VIRTUAL_PREFIX))
        .map(|m| m.name.clone())
        .collect();
    let Some(home) = monitors.iter().find(|m| !m.name.starts_with("XR-")).map(|m| m.workspace) else { return };
    let all_clients = hypr::clients_with_monitors(&monitors).unwrap_or_default();
    let mut space_count = 0usize;
    for c in &all_clients {
        if c.workspace_name == SPACE_WS {
            let _ = hypr::eval(&format!(
                r#"hl.dispatch(hl.dsp.window.float({{ action = "unset", window = "address:{}" }})) hl.dispatch(hl.dsp.window.move({{ workspace = "{home}", follow = false, window = "address:{}" }}))"#,
                c.address, c.address
            ));
            space_count += 1;
        }
    }
    if space_count > 0 {
        let _ = hypr::plugin("keepalive clear");
        eprintln!("put back {space_count} window(s) an earlier run left in the space");
    }
    if ours.is_empty() {
        return;
    }
    for c in all_clients.iter().filter(|c| ours.contains(&c.monitor)) {
        let _ = hypr::fullscreen(&c.address, false);
        if c.monitor == STAGE {
            let _ = hypr::float(&c.address, false);
        }
        let _ = hypr::move_window(&c.address, home);
    }
    unbare_all();
    for name in &ours {
        let _ = hypr::remove_output(name);
    }
    eprintln!("put back what an earlier run left: {}", ours.join(", "));
}

/// Every bare-workspace rule off (at the end, and after a run that died).
pub fn unbare_all() {
    let _ = hypr::eval("if XRWARP_WSRULES then for _, r in pairs(XRWARP_WSRULES) do r:set_enabled(false) end end");
}

fn workspace_of(name: &str) -> Option<i64> {
    hypr::brief_monitors().ok()?.into_iter().find(|m| m.name == name).map(|m| m.workspace)
}

fn run(op: Op, states: &Mutex<HashMap<String, State>>) {
    match op {
        Op::Open { name, px, scale, at, bare, window } => {
            let mut created = false;
            let made = (|| -> anyhow::Result<i64> {
                let exists = hypr::brief_monitors()?.iter().any(|m| m.name == name);
                if !exists {
                    let out = hypr::request(&format!("output create headless {name}"))?;
                    anyhow::ensure!(out.trim().eq_ignore_ascii_case("ok"), "Hyprland wouldn't make {name}: {}", out.trim());
                    created = true;
                }
                rule(&name, px, scale, at)?;
                // Omarchy gives a new monitor a workspace of its own block: let it settle first.
                let mut ws = None;
                for _ in 0..40 {
                    std::thread::sleep(Duration::from_millis(25));
                    if let Some(w) = workspace_of(&name) {
                        ws = Some(w);
                        break;
                    }
                }
                anyhow::ensure!(ws.is_some(), "{name} never appeared");
                std::thread::sleep(Duration::from_millis(250));
                let ws = workspace_of(&name).context_none("its workspace")?;
                if bare {
                    bare_workspace(ws, true);
                }
                if let Some(a) = &window {
                    let _ = hypr::eval(&format!(
                        r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 0, client = 0, window = "address:{a}" }})) hl.dispatch(hl.dsp.window.move({{ workspace = "{ws}", follow = false, window = "address:{a}" }})) hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 2, client = 0, window = "address:{a}" }}))"#
                    ));
                    eprintln!("[displays] window {a} on {name} (workspace {ws})");
                }
                Ok(ws)
            })();
            match made {
                Ok(ws) => {
                    eprintln!("[displays] {name}: {}x{} at scale {scale:.4}, workspace {ws}", px.0, px.1);
                    set(states, &name, State::Open { ws });
                }
                Err(e) => {
                    eprintln!("[displays] couldn't make {name}: {e:#}");
                    if created {
                        let _ = hypr::remove_output(&name);
                    }
                    set(states, &name, State::Failed(format!("{e:#}")));
                }
            }
        }
        Op::Update { name, px, scale, at } => {
            if let Err(e) = rule(&name, px, scale, at) {
                eprintln!("[displays] {name}: {e:#}");
            }
        }
        Op::Close { name, home, fallback_ws } => {
            let mons = hypr::brief_monitors().unwrap_or_default();
            let mon = mons.iter().find(|m| m.name == name);
            let ws = mon.map(|m| m.workspace);
            let has_id = mon.is_some();
            let on: Vec<hypr::Client> = hypr::clients_with_monitors(&mons)
                .unwrap_or_default()
                .into_iter()
                .filter(|c| Some(c.workspace) == ws || (has_id && c.monitor == name))
                .collect();
            for c in &on {
                let to = match &home {
                    Some((a, h)) if *a == c.address && *h != 0 => *h,
                    _ => fallback_ws,
                };
                let _ = hypr::eval(&format!(
                    r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 0, client = 0, window = "address:{}" }})) hl.dispatch(hl.dsp.window.move({{ workspace = "{to}", follow = false, window = "address:{}" }}))"#,
                    c.address, c.address
                ));
            }
            if let Some(ws) = ws {
                bare_workspace(ws, false);
            }
            let _ = hypr::remove_output(&name);
            states.lock().unwrap().remove(&name);
            eprintln!("[displays] {name} closed, {} window(s) moved off it", on.len());
        }
        Op::Place { address, rect, adopt } => {
            let r = (|| -> anyhow::Result<()> {
                if adopt {
                    // Single batched Lua eval instead of 4 separate socket round-trips.
                    hypr::eval(&format!(
                        r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 0, client = 0, window = "address:{address}" }})) hl.dispatch(hl.dsp.window.move({{ workspace = "{SPACE_WS}", follow = false, window = "address:{address}" }})) hl.dispatch(hl.dsp.window.float({{ action = "set", window = "address:{address}" }})) hl.dispatch(hl.dsp.window.resize({{ x = {}, y = {}, window = "address:{address}" }}))"#,
                        rect.2, rect.3
                    ))?;
                    if let Err(e) = hypr::plugin(&format!("keepalive add {address}")) {
                        eprintln!("[displays] {address} won't be kept drawing: {e:#}");
                    }
                    Ok(())
                } else {
                    hypr::eval(&format!(r#"hl.dispatch(hl.dsp.window.resize({{ x = {}, y = {}, window = "address:{address}" }}))"#, rect.2, rect.3))
                }
            })();
            if let Err(e) = r {
                eprintln!("[displays] couldn't place {address}: {e:#}");
            }
        }
        Op::Unplace { address, ws } => {
            let _ = hypr::plugin(&format!("keepalive remove {address}"));
            let _ = hypr::eval(&format!(
                r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 0, client = 0, window = "address:{address}" }})) hl.dispatch(hl.dsp.window.float({{ action = "unset", window = "address:{address}" }})) hl.dispatch(hl.dsp.window.move({{ workspace = "{ws}", follow = false, window = "address:{address}" }}))"#
            ));
        }
        Op::Windowed { address } => {
            let _ = hypr::eval(&format!(r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 0, client = 2, window = "address:{address}" }}))"#));
        }
        Op::CloseSpace { fallback_ws } => {
            let _ = hypr::plugin("keepalive clear");
            let on: Vec<hypr::Client> = hypr::clients().unwrap_or_default().into_iter().filter(|c| c.workspace_name == SPACE_WS).collect();
            for c in &on {
                let _ = hypr::eval(&format!(
                    r#"hl.dispatch(hl.dsp.window.fullscreen_state({{ internal = 0, client = 0, window = "address:{}" }})) hl.dispatch(hl.dsp.window.float({{ action = "unset", window = "address:{}" }})) hl.dispatch(hl.dsp.window.move({{ workspace = "{fallback_ws}", follow = false, window = "address:{}" }}))"#,
                    c.address, c.address, c.address
                ));
            }
            if !on.is_empty() {
                eprintln!("[displays] space closed, {} window(s) put back", on.len());
            }
        }
        Op::MoveWindow { address, ws } => {
            let _ = hypr::move_window(&address, ws);
        }
        Op::Retire { name, to } => {
            for w in hypr::workspaces().unwrap_or_default().into_iter().filter(|w| w.monitor == name) {
                let _ = hypr::move_workspace(w.id, &to);
            }
            let _ = hypr::remove_output(&name);
            eprintln!("[displays] {name} taken out; its workspaces are on {to}");
        }
    }
}

trait ContextNone<T> {
    fn context_none(self, what: &str) -> anyhow::Result<T>;
}
impl<T> ContextNone<T> for Option<T> {
    fn context_none(self, what: &str) -> anyhow::Result<T> {
        self.ok_or_else(|| anyhow::anyhow!("no {what}"))
    }
}
