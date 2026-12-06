# xr-warp

Your connected monitors, held still around you in XREAL 1S glasses, on Hyprland.

Anchoring and lens correction work as in the Mac app (xreal-spaces): **host render**. We track the head
from the glasses' IMU (error-state Kalman filter with the factory calibration: display mount, gyro offset
vs temperature), draw every monitor from that pose into a 1920x1200@60 frame spanning the displays' real
angle, stamp the pose into the frame's top two rows, and stream our pose to the glasses ~1000 times a
second. The glasses' X1 re-aims each strip to the newest pose just before it lights up and corrects for
the lenses.

Monitors are placed as they sit in Hyprland's layout; the focused one is straight ahead, 40° wide.

## Run

Glasses on firmware 2.1.0+, plugged in (USB-C with DisplayPort), showing up in `hyprctl monitors`.

```sh
cargo build --release
target/release/xr-warp                 # Ctrl+C quits and puts the glasses back
target/release/xr-warp --recenter      # from another shell or a key binding
target/release/xr-warp --help
```

It switches the glasses to 16:10, 1920x1200@60 at scale 1, Follow mode, stabilizer off, and puts all of
that back on exit (or on the next start, if a run died: `~/.local/state/xr-warp/before.json`).

**Mirrored (the default).** Your monitors keep working as always (workspaces, Super+number, the
cursor) but their panels go black: their gamma ramps are set to zero, which darkens the panel and not
what Hyprland composites, so the glasses still see them. If xr-warp stops or dies, Hyprland puts the
gamma back. `--lit` keeps them showing. The glasses show them, placed as on your desk, plus any windows
and virtual monitors you add to the space.

**Dragging a window out.** Drag a window (Super+drag, or by its title or tab strip) to an edge of a
screen with nothing beyond it and hold it there a moment: an outline shows in the glasses beyond the
edge. Drop it, and it's on a display of its own there.

**Level: Super + Alt + O** (`xr-warp --level`, or Level in the space's toolbar). Where you look now
becomes straight ahead, and the screens move up or down to your eyes' height. The head poses themselves
are never tilted (that threw off the glasses' own correction as you moved).

**Glasses mode** (`--glasses-mode`). Your monitors go dark (black, a small glasses glyph and the way back)
and everything on them moves into the glasses. Each monitor gets a virtual twin (`XR-DP-7`, a headless
Hyprland monitor of the same size) and its workspaces move there. Watch out: Omarchy's Super+number binds
tie workspaces to the real monitors, so a workspace opened after the start can land on a dark monitor.

**The space around you.** Screens and windows are flat panels on a sphere round you, placed as on
upstream's spatial desk (pablo-collantes/xreal-spatial-desk). There are three kinds:

- **Monitors**: the twins of your real monitors.
- **Windows**: one app, standing on its own. All of them float side by side, with gaps between, on
  one hidden headless output (`XR-STAGE`, below everything in Hyprland's layout), and each is cut out of
  that output's picture. They aren't monitors of their own, so Omarchy gives them no workspaces, and a
  video's fullscreen stays inside the window.
- **Virtual monitors**: extra screens (`XR-V-n`) that tile like any monitor.

**Super + Alt + P** (`xr-warp --send`) puts the active window into the space where you look; pressed
on a window that's already there, it sends it back. When a window's app closes, its display stays
empty, and the next window opened on it fills it.

**One cursor, always in the space.** xr-warp's Hyprland plugin (`hypr-plugin/`, below) hands it
the mouse's motion, buttons and wheel instead of moving Hyprland's cursor; the mouse itself stays
Hyprland's device (no `input` group, no udev rule). The cursor is a direction in the space and moves
through it at the speed of whatever it's over: a screen's own points on a screen, the same feel in
the gaps between. It never jumps a gap. On a screen it is Hyprland's own cursor (shape, binds,
window drags, everything as usual: the plugin warps it to the exact spot and gives the clicks back);
over a window in the space the plugin sends the pointer to that window; anywhere else xr-warp draws
the same arrow. A button pressed on a screen stays with it until you let go: drag a window off a
screen into the empty space and let go there, and it's out in the space where you dropped it. If
xr-warp stops answering, the plugin gives the mouse back to Hyprland after a second and a half;
when xr-warp exits, at once.

**Windows in the space** live on a hidden Hyprland workspace (`special:xrspace`), floating at the
size you gave them; the plugin keeps them drawing although nothing shows them, and each is captured
on its own. Leaving the space (or quitting) puts them back on your workspaces.

**Recording what the glasses show** (`--record`, or `xr-warp --record-toggle` / Record in the bar's
panel while it runs). Writes an HEVC video (VAAPI, x264 if there's none) to `~/Videos/xr-warp-DATE.mp4`;
`--record FILE` or `--record DIR` puts it elsewhere, and an existing file is never overwritten.
Two views:

- **smooth** (default): the space drawn a second time for the video, 1920x1080 at 30 fps, from a camera
  that follows where you look, eased, level (no roll), and 30% wider than the glasses. Nice to watch.
- **raw** (`--record-view raw`, or `--record-toggle raw`): the glasses' own frame at 60 fps, as drawn
  for your head pose. Every small head movement is in it.

Neither has the glasses' own last correction (late warp, lenses) or the world behind the glasses. The
frames come off the GPU a couple of frames late, through a ring of pixel buffers, so the glasses never
wait on the recording: if the encoder falls behind, video frames are dropped (and counted in the log),
never the glasses'. `--record-fps N` sets the rate. The desktop's sound (what your default output
plays) is recorded too, started with the video; `--record-mute` (or `--record-toggle mute`) leaves it
out. Ctrl+C finishes the file properly, and the file still plays if xr-warp dies.

**The plugin**: `make -C hypr-plugin`, then `hyprctl plugin load $PWD/hypr-plugin/xrwarp.so` (add
that to your Hyprland autostart to keep it). It only loads into the Hyprland it was built against:
rebuild it after every Hyprland update. `make` also checks that everything it calls is exported by
your Hyprland, since a missing one would only show when called (and take Hyprland down).

Without the plugin, the old way: each output is parked apart in Hyprland's layout, and pushing
the cursor off an edge with nothing close beyond takes it out into the space (Super + Alt + Q,
`xr-warp --arrange`, also does). The keyboard always stays with the window you were using.

Nothing shows on a screen until the cursor comes near it in the space. Then:

| Handle | |
|---|---|
| The bar under it | drag to move it; it snaps side by side, tops or middles lined up |
| A corner | drag to resize |
| ✕ (left of the bar) | take it out; a window goes back to your monitors |
| ••• (right of the bar) | resolution, scale, size, curved, bring to where you look, pull a window out of it, take out (right click a handle, too) |
| + beside it | a new virtual monitor there, side by side |

On a screen, the bar shows at its foot when the cursor is near the bottom: carry on down to take hold
of it. A corner resizes from just outside it. A toolbar below where you look, while the cursor is in the space, has: Add monitor, Add window
(the one you used last), Pull out (then drag a window out of a screen), Move all, Centre (everything
where you look) and Level. The wheel over a screen scrolls it as always; over empty space, it zooms everything.
Right click empty space for the space's menu.

Nothing is left overlapping. A window that opens on the glasses' own output is moved onto the screen
you're looking at. Windows with no class (Chromium can have none) are known by their program's name.

Taking out a monitor twin moves its workspaces to the nearest screen. The layout is kept in
`~/.local/state/xr-warp/layout.json`: windows go back to their places when their app opens again,
and virtual monitors come back.

**Super + Alt + Esc** (`xr-warp --stop`) leaves: it stops xr-warp, which puts everything back; if xr-warp
isn't running (it died), it puts back what it left. `xr-warp --restore` does only the latter. If the
glasses' display goes away, a watchdog does the same and quits. Where this is going: `docs/plan.md`.

## Glasses buttons

In host render the firmware sees presses but won't act on them, so xr-warp does (as the Mac app):

| Button | What |
|---|---|
| Brightness up / down | First press opens a menu in front of you; then they step the highlighted setting |
| Main button, click (menu open) | Switch between Brightness (0–9) and Transparency (3 tint levels; up = lighter) |
| Main button, long press | Recenter |

The menu closes 3 s after the last press. The glasses don't report either level, so they're remembered in
`~/.config/xr-warp/settings.json` (defaults 6 and 1) and applied at start.

Presses are read from the glasses' own log (control 0x2828; they connect back to port 51989). A firewall
that drops that connection hangs the glasses' control port until a replug, so xr-warp only turns the log on
when ufw is off or allows it on the glasses' interface:

```sh
sudo ufw allow in proto tcp from 169.254.0.0/16 to any port 51989   # no interface: its name changes between plug-ins
```

The log is kept in `~/.cache/xr-warp/glasses-log-*.txt`, and xr-warp reports whether the glasses say they
are holding the picture.

`--preview OUTPUT` runs without glasses: it draws on that Hyprland output with the head swaying, for
checking capture and rendering.

## Omarchy bar

`omarchy/therion.xr-warp` is an Omarchy shell plugin: a glasses icon in the top bar while the glasses are
plugged in (dim: xr-warp off; lit: screens held still; red: the glasses refused host render, say they
aren't holding the picture, or the last run failed). Left click opens a panel with the run's status
(screens, frame rate, poses/s, brightness, transparency, buttons, firmware, uptime), a switch to start or
stop xr-warp, Recenter and the log; right click recenters (or starts xr-warp).

```sh
cp -r omarchy/therion.xr-warp ~/.config/omarchy/plugins/
ln -sf "$PWD/target/release/xr-warp" ~/.local/bin/xr-warp
omarchy bar put therion.xr-warp --section right
```

It reads `$XDG_RUNTIME_DIR/xr-warp/status.json`, which xr-warp rewrites as it goes and removes on a clean
exit (a failed run leaves `phase: "failed"` and the error). Started from the bar, xr-warp's output goes to
`~/.cache/xr-warp/run.log`. Also over IPC: `omarchy-shell therion.xr-warp start|stop|recenter|status`.

## Simulation

Everything about the space can be tried without glasses and without touching your session: a
nested Hyprland in a window, with two fake monitors (SIM-A, SIM-B, a gap between) and its own
runtime directory (`/run/user/$UID/xs`).

```sh
cd scripts/sim
eval "$(python3 sim.py nested-cmd)" &        # the nested Hyprland
python3 sim.py up                             # its fake monitors, and the plugin loaded
env $(python3 sim.py env) XR_WARP_LOOK="0 0" ../../target/release/xr-warp --preview WAYLAND-1 --lit &
python3 test_cursor.py && python3 test_window.py
python3 sim.py down
```

`XR_WARP_SIM_MOUSE=1` (in `sim.py env`) lets ctl `mouse move|down|up|click|wheel|key` drive a mouse
that isn't there, through the plugin, as a real one would come. `test_release.py` (xr-warp stopped)
checks that the plugin gives the mouse back. ctl `state` and `look YAW PITCH` help with your own.

## Files

| | |
|---|---|
| `src/hostrender.rs` | Pose messages, frame record, pixel code, calibration parsing (golden-tested against the Mac app) |
| `src/control.rs` | Control port 52999: framing, requests, reconnecting connection |
| `src/imu.rs` | IMU stream 52998 |
| `src/tracker.rs` | Kalman filter + head tracker |
| `src/capture.rs` | Monitor capture (ext-image-copy-capture): zero copy into GBM dmabufs, shared memory as a fallback |
| `src/render.rs` | Overlay on the glasses' monitor, EGL/GLES, dmabuf import + GPU copy into mipmapped textures, record stamp |
| `src/hypr.rs` | Hyprland instance, monitors, modes |
| `src/netlog.rs` | The glasses' own log: firewall check, button gestures, "holding the picture" status |
| `src/menu.rs` | Button rules, remembered levels, the menu panel |
| `src/status.rs` | Status file for the Omarchy bar plugin |
| `src/takeover.rs` | Glasses mode: virtual twins, workspaces moved over and back |
| `src/cover.rs` | The dark monitors' cover |
| `src/space.rs` | The items in the space: surfaces (flat or curved), hits, crossing, snapping, layout file |
| `src/desk.rs` | The space at work: windows adopted and restored, cursor crossing, the space and its handles, the scene |
| `src/mouse.rs` | The mouse, ours through the plugin: one cursor through the space, Hyprland's cursor warped onto screens, input to windows in the space |
| `hypr-plugin/` | The Hyprland plugin: the mouse handed over (`capture`), pointer and keyboard straight to windows, keep-alive for hidden windows, drag events |
| `scripts/sim/` | The simulation: a nested Hyprland with fake monitors, a probe window, and tests (`test_cursor.py`, `test_window.py`, `test_release.py`) |
| `src/displays.rs` | Hyprland worker: window displays and virtual monitors opened, filled, closed |
| `src/arrange_input.rs` | The space's input: a locked pointer on an overlay (the keyboard stays with your window) |
| `src/ui.rs` | Pills, captions, the menu and the cursor, painted into sprites |
| `src/ctl.rs` | `$XDG_RUNTIME_DIR/xr-warp/ctl.sock`: `send`, `arrange`, `recenter` (and `ev …`, scripted space input for tests) for a running xr-warp |
| `omarchy/therion.xr-warp/` | The bar plugin (QML; `node test/model.test.js` tests its logic) |
