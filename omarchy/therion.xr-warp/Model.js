.pragma library

// Pure logic for the xr-warp widget: reading xr-warp's status file and the
// glasses' monitor out of `hyprctl monitors all -j` (or a leased DRM connector).
// No QML, so it is testable with node (test/model.test.js).

var MAX_TEXT = 300
var PHASES = ["starting", "running", "stopping", "failed"]
var RUNNING_STATES = ["starting", "holding", "adrift", "flat", "stopping"]

function clip(value) {
  var s = value === undefined || value === null ? "" : String(value)
  return s.length > MAX_TEXT ? s.slice(0, MAX_TEXT) + "…" : s
}

function intOr(value, fallback) {
  var n = Number(value)
  return isFinite(n) && Math.floor(n) === n ? n : fallback
}

// "Nreal XREAL 1S" (Hyprland's description: make, then model) reads as "XREAL 1S".
function modelName(value) {
  return clip(String(value || "").replace(/^Nreal\s+/i, "").trim())
}

// xr-warp's status.json, bounded and typed; null if it isn't one.
function parseStatus(text) {
  var v
  try { v = JSON.parse(text) } catch (e) { return null }
  if (!v || typeof v !== "object" || Array.isArray(v)) return null
  var pid = intOr(v.pid, 0)
  if (pid <= 1) return null
  var screens = Array.isArray(v.screens) ? v.screens.slice(0, 16).map(clip) : []
  return {
    pid: pid,
    phase: PHASES.indexOf(v.phase) >= 0 ? v.phase : "starting",
    output: clip(v.output),
    model: modelName(v.model),
    firmware: clip(v.firmware),
    screens: screens,
    hostRender: v.host_render === true,
    held: v.held === true ? true : v.held === false ? false : null,
    buttons: v.buttons === true,
    buttonsOff: clip(v.buttons_off),
    brightness: intOr(v.brightness, -1),
    tint: intOr(v.tint, -1),
    fps: typeof v.fps === "number" && isFinite(v.fps) ? Math.round(v.fps) : -1,
    posesPerSec: typeof v.poses_per_s === "number" && isFinite(v.poses_per_s) ? Math.round(v.poses_per_s) : -1,
    error: clip(v.error),
    started: intOr(v.started, 0),
    updated: intOr(v.updated, 0)
  }
}

// The XREAL monitor in `hyprctl monitors all -j`, or null.
function findGlasses(text) {
  var list
  try { list = JSON.parse(text) } catch (e) { return null }
  if (!Array.isArray(list)) return null
  for (var i = 0; i < list.length; i++) {
    var m = list[i]
    if (m && String(m.description || "").indexOf("XREAL") >= 0) {
      return {
        name: clip(m.name),
        model: modelName(String(m.model || "").indexOf("XREAL") >= 0 ? m.model : m.description),
        mode: intOr(m.width, 0) + "x" + intOr(m.height, 0) + "@" + Math.round(Number(m.refreshRate) || 0),
        disabled: m.disabled === true
      }
    }
  }
  return null
}

// Fallback for DRM-leased glasses (non-desktop EDID, not listed in `hyprctl monitors`):
// a single connector name like "DP-2" discovered from `/sys/class/drm`.
function leasedGlasses(connector) {
  var name = clip(String(connector || "").trim())
  if (!name) return null
  return { name: name, model: "XREAL glasses", mode: "leased", disabled: false }
}

// One word for the bar and the panel:
//   off        no glasses, xr-warp not running
//   ready      glasses plugged in, xr-warp not running
//   failed     xr-warp's last run ended with an error
//   starting   xr-warp is setting the glasses up
//   holding    host render on, the glasses hold the picture (or haven't said)
//   adrift     host render on but the glasses say they aren't holding it
//   flat       running, but the glasses refused or didn't answer host render
//   stopping   putting the glasses back
function stateOf(status, alive, glasses) {
  if (status && alive) {
    if (status.phase === "starting") return "starting"
    if (status.phase === "stopping") return "stopping"
    if (!status.hostRender) return status.phase === "running" ? "flat" : "starting"
    return status.held === false ? "adrift" : "holding"
  }
  if (status && status.phase === "failed" && glasses) return "failed"
  return glasses ? "ready" : "off"
}

function running(state) {
  return RUNNING_STATES.indexOf(state) >= 0
}

function uptime(startedUnix, nowMs) {
  if (!startedUnix) return ""
  var s = Math.max(0, Math.floor(nowMs / 1000) - startedUnix)
  var h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60)
  return h > 0 ? h + " h " + m + " min" : m > 0 ? m + " min" : s + " s"
}
