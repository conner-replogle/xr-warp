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

`--preview OUTPUT` runs without glasses: it draws on that Hyprland output with the head swaying, for
checking capture and rendering.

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

The glasses' own log (0x2828) is never turned on: with ufw it hangs their control port.
