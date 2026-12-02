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

**Glasses mode.** While it runs, your monitors go dark (black, a small glasses glyph and the way back) and
everything on them moves into the glasses: each monitor gets a virtual twin (`XR-DP-7`, a headless
Hyprland monitor of the same size, placed as on your desk) and its workspaces move there, so tiling and
every Super binding work as before. The cursor stays in the glasses. `--no-takeover` shows the monitors
as they are instead.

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
sudo ufw allow in on eth1 proto tcp from 169.254.0.0/16 to any port 51989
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
| `omarchy/therion.xr-warp/` | The bar plugin (QML; `node test/model.test.js` tests its logic) |
