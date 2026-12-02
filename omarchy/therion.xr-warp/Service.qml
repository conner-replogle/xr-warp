import QtQuick
import Quickshell
import Quickshell.Io
import "Model.js" as Model

// xr-warp as the bar sees it: its status file (written by xr-warp itself at
// $XDG_RUNTIME_DIR/xr-warp/status.json), whether that process still lives,
// and whether Hyprland has an XREAL monitor.
Item {
  id: root
  visible: false

  property var settings: ({})

  readonly property string command: String(settings && settings.command ? settings.command : "xr-warp")
  readonly property int pollIntervalSec: Math.max(1, Math.min(60, Number(settings && settings.pollIntervalSec) || 3))
  readonly property string runtimeDir: Quickshell.env("XDG_RUNTIME_DIR") || "/tmp"
  readonly property string statusPath: runtimeDir + "/xr-warp/status.json"
  readonly property string logPath: (Quickshell.env("HOME") || "") + "/.cache/xr-warp/run.log"

  property var status: null
  property bool alive: false
  property var glasses: null
  property bool launching: false
  property real now: Date.now()

  readonly property string state: launching && !alive ? "starting" : Model.stateOf(status, alive, glasses)
  readonly property bool running: Model.running(state)
  readonly property bool busy: state === "starting" || state === "stopping"

  function refresh() {
    statusFile.reload()
    if (!monitorsProcess.running) monitorsProcess.running = true
    checkAlive()
  }

  function checkAlive() {
    if (!status) { alive = false; return }
    if (aliveProcess.running) return
    // The pid goes in as an argument, never into the script text.
    aliveProcess.command = ["sh", "-c", "[ \"$(cat /proc/$0/comm 2>/dev/null)\" = xr-warp ]", String(status.pid)]
    aliveProcess.running = true
  }

  function sendSignal(name) {
    if (!status || !alive) return false
    Quickshell.execDetached(["kill", "-" + name, String(status.pid)])
    return true
  }

  function start() {
    if (running || !glasses) return false
    launching = true
    launchTimer.restart()
    // ~/.local/bin and ~/.cargo/bin may not be on the shell's PATH.
    Quickshell.execDetached(["sh", "-c",
      "mkdir -p \"$(dirname \"$1\")\"; PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:$PATH\" exec \"$0\" >\"$1\" 2>&1",
      root.command, root.logPath])
    fastTimer.restart()
    return true
  }

  function stop() { if (sendSignal("TERM")) fastTimer.restart(); return alive }
  function recenter() { return sendSignal("USR1") }
  function openLog() { Quickshell.execDetached(["xdg-open", root.logPath]) }

  function summary() {
    var s = root.state
    if (status && alive) s += " pid " + status.pid + (status.fps >= 0 ? " " + status.fps + " fps" : "")
    if (glasses) s += " on " + glasses.name
    return s
  }

  FileView {
    id: statusFile
    path: root.statusPath
    watchChanges: true
    printErrors: false
    onLoaded: { root.status = Model.parseStatus(text()); root.checkAlive() }
    onLoadFailed: { root.status = null; root.alive = false }
    onFileChanged: reload()
  }

  Process {
    id: aliveProcess
    running: false
    onExited: function(exitCode) {
      root.alive = exitCode === 0
      if (root.alive) root.launching = false
    }
  }

  Process {
    id: monitorsProcess
    running: false
    command: ["hyprctl", "monitors", "all", "-j"]
    stdout: StdioCollector { id: monitorsOut; waitForEnd: true }
    onExited: function(exitCode) {
      if (exitCode === 0) root.glasses = Model.findGlasses(monitorsOut.text)
    }
  }

  Timer {
    interval: root.pollIntervalSec * 1000
    repeat: true
    running: true
    triggeredOnStart: true
    onTriggered: { root.now = Date.now(); root.refresh() }
  }

  // Quicker checks while xr-warp starts or stops.
  Timer {
    id: fastTimer
    property int ticks: 0
    interval: 700
    repeat: true
    onRunningChanged: if (running) ticks = 0
    onTriggered: {
      root.refresh()
      if (++ticks >= 20) stop()
    }
  }

  // A launch that never wrote its status (bad program path) stops saying "starting".
  Timer {
    id: launchTimer
    interval: 8000
    onTriggered: root.launching = false
  }
}
