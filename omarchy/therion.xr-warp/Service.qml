import QtQuick
import Quickshell
import Quickshell.Hyprland
import Quickshell.Io
import "Model.js" as Model

// xr-warp as the bar sees it: its status file (written by xr-warp itself at
// $XDG_RUNTIME_DIR/xr-warp/status.json), whether that process still lives,
// and whether XREAL glasses are connected (as a Hyprland monitor or DRM lease).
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
  property real launchStartedSec: 0
  property real now: Date.now()
  property string lastStatusText: ""
  property string lastMonitorsKey: ""

  readonly property string state: launching && !alive ? "starting" : Model.stateOf(status, alive, glasses)
  readonly property bool running: Model.running(state)
  readonly property bool busy: state === "starting" || state === "stopping"

  function refresh() {
    statusFile.reload()
    probeMonitors()
  }

  function probeMonitors() {
    if (!monitorsProcess.running) monitorsProcess.running = true
  }

  function checkAlive() {
    if (!status) { alive = false; return }
    // Don't keep spawning checks forever for a dead crashed PID.
    if (status.phase === "failed" && !alive && !launching) return
    if (aliveProcess.running) return
    // Single-process shell builtin (no subshell `cat` fork); works with renamed/wrapped commands too.
    var comm = root.command.split("/").pop() || "xr-warp"
    aliveProcess.command = ["sh", "-c", "read -r c < \"/proc/$0/comm\" 2>/dev/null && [ \"$c\" = \"$1\" ]", String(status.pid), comm]
    aliveProcess.running = true
  }

  function sendSignal(name) {
    if (!status || !alive) return false
    Quickshell.execDetached(["kill", "-" + name, String(status.pid)])
    return true
  }

  function start() {
    if (running || !glasses) return false
    launchStartedSec = Math.floor(Date.now() / 1000)
    launching = true
    launchTimer.restart()
    // ~/.local/bin and ~/.cargo/bin may not be on the shell's PATH.
    Quickshell.execDetached(["sh", "-c",
      "mkdir -p \"$(dirname \"$1\")\"; PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:$PATH\" exec \"$0\" >\"$1\" 2>&1",
      root.command, root.logPath])
    fastTimer.restart()
    return true
  }

  function stop() {
    var sent = sendSignal("TERM")
    if (sent) fastTimer.restart()
    return sent
  }
  function recenter() { return sendSignal("USR1") }
  function openLog() { Quickshell.execDetached(["xdg-open", root.logPath]) }

  function summary() {
    var s = root.state
    if (status && alive) s += " pid " + status.pid + (status.fps >= 0 ? " " + status.fps + " fps" : "")
    if (glasses) s += " on " + glasses.name
    return s
  }

  // Event-driven monitor hotplug via Hyprland's event socket.
  Connections {
    target: Hyprland
    function onRawEvent(event) {
      var n = event && event.name ? String(event.name) : ""
      if (n === "monitoradded" || n === "monitoraddedv2" || n === "monitorremoved" || n === "monitorremovedv2")
        root.probeMonitors()
    }
  }

  FileView {
    id: statusFile
    path: root.statusPath
    watchChanges: true
    printErrors: false
    onLoaded: {
      var t = text()
      if (t !== root.lastStatusText) {
        root.lastStatusText = t
        root.status = Model.parseStatus(t)
        if (root.launching && root.status && root.status.phase === "failed" && root.status.started >= root.launchStartedSec)
          root.launching = false
      }
      root.checkAlive()
    }
    onLoadFailed: {
      root.lastStatusText = ""
      var hadStatus = root.status !== null
      if (hadStatus) root.status = null
      root.alive = false
      if (hadStatus) root.probeMonitors()
    }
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

  // Checks Hyprland monitors and falls back to /sys/class/drm for non-desktop DRM-leased glasses.
  Process {
    id: monitorsProcess
    running: false
    command: ["sh", "-c",
      "m=$(hyprctl monitors all -j 2>/dev/null || echo '[]'); " +
      "case \"$m\" in *XREAL*) printf 'H%s' \"$m\"; exit 0;; esac; " +
      "for e in /sys/class/drm/card*-*/edid; do d=$(dirname \"$e\"); " +
      "[ \"$(cat \"$d/status\" 2>/dev/null)\" = connected ] || continue; " +
      "if grep -aq XREAL \"$e\" 2>/dev/null; then n=$(basename \"$d\"); printf 'L%s' \"${n#*-}\"; exit 0; fi; done; " +
      "printf 'H%s' \"$m\""]
    stdout: StdioCollector { id: monitorsOut; waitForEnd: true }
    onExited: function(exitCode) {
      if (exitCode !== 0) return
      var raw = monitorsOut.text || ""
      if (raw === root.lastMonitorsKey) return
      root.lastMonitorsKey = raw
      if (raw.charAt(0) === "L") root.glasses = Model.leasedGlasses(raw.slice(1))
      else root.glasses = Model.findGlasses(raw.slice(1))
    }
  }

  // Fallback poll: fast while xr-warp is running, gentle (30s) when idle (hotplug is event-driven).
  Timer {
    interval: (root.running ? root.pollIntervalSec : Math.max(15, root.pollIntervalSec * 5)) * 1000
    repeat: true
    running: true
    triggeredOnStart: true
    onTriggered: root.refresh()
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
