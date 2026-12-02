# xr-warp: the glasses as your desk

Where this is going: while xr-warp runs, your real monitors go dark and everything moves into the glasses.
Straight ahead is a screen like the monitor you had there; around it, more screens and single windows
(Spotify, YouTube) wherever you put them, with black space between. The mouse goes from one to the next
the way you'd expect, diagonals included. Hold Super+Alt and you step back into **metaspace**: the whole
space zoomed out, where you move and resize screens and windows. Clean, quiet, Apple-like.

Decided (2026-12-02):

| | |
|---|---|
| Trigger | Starting xr-warp (bar switch or command); stopping it brings everything back |
| Real monitors meanwhile | Black, with a small dim glasses glyph and the escape key; powered, so coming back is instant |
| Screens at the start | Mirror the real monitors: same size, placed as on the desk, their workspaces moved over unchanged |
| Metaspace | Hold Super+Alt; release to drop back in |
| Escape | Super+Alt+Escape stops xr-warp and puts everything back, even if xr-warp died |

## The one idea: the space is a Hyprland monitor whose pixels are angles

Hyprland already does everything a desk needs: focus, the cursor crossing between things, dragging,
tiling, keyboard. So the glasses' space is built out of Hyprland monitors, laid out in Hyprland's global
coordinates at **45 px per degree** (the glasses' own sharpness: 1920 px over 42.3°), yaw to the right,
pitch down:

```
 Hyprland layout (x = yaw, y = pitch), far from the real monitors so the cursor can't wander back
 ┌──────────────────────── canvas: XR-SPACE (free windows, black) ───────────────────────┐
 │        ┌─ Spotify ─┐                                                                │
 │        └───────────┘     ┌──────── XR-DP-7 (screen) ────────┐                       │
 │  ┌── XR-DP-4 ──┐         │  workspace 1, tiled as on DP-7   │     ┌─ YouTube ─┐     │
 │  │  ws 11      │         └──────────────────────────────────┘     └───────────┘     │
 │  └─────────────┘                                                                    │
 └───────────────────────────────────────────────────────────────────────────────────────┘
```

- **Screens** are headless monitors (`hyprctl output create headless XR-DP-7`) with real workspaces, so
  tiling and every Super binding work unchanged.
- **Free windows** are floating windows on one more headless monitor, the canvas, around the screens.
  A window at canvas pixel (x, y) is shown at yaw x/45°, pitch y/45° — so where Hyprland's cursor goes
  is exactly where you see it go. The canvas is black: that's the space between things.
- Monitors can't overlap in Hyprland, so the canvas is cut into rectangles around the screens (a few
  headless monitors: above, below, left, right of the screen row). Cut lines are invisible; the cursor
  crosses them like any monitor edge. Tested: Hyprland 0.56 makes headless monitors up to 16000x4000.
- xr-warp captures each of these monitors (zero copy, as now) and draws each on its patch of the sphere,
  from the head pose, with host render holding them still.

## Pieces

### 1. Glasses mode (takeover) — built 2026-12-02 (tested in a spare Hyprland; not yet with the glasses)
- At start (after the glasses' mode switch): for each real monitor, a headless twin `XR-<name>` of the
  same mode and scale, placed far right of the real layout, keeping the monitors' relative positions.
- Move every workspace from each real monitor to its twin; warp the cursor to the twin straight ahead.
  The real monitors keep an empty workspace and are covered by a black layer with the glyph and
  "Super+Alt+Esc to leave". They are not next to the twins in the layout, so the cursor can't reach them.
- Capture the twins instead of the real monitors.
- Everything is in the state file (`before.json`): which workspaces were where, which outputs we made.
  Restore = move workspaces home, remove our outputs, close the covers. It runs at a normal exit, from
  the watchdog, from `xr-warp --restore`, and from `xr-warp --stop` when no xr-warp is running.
- Omarchy re-homes workspaces whenever a monitor comes or goes (`monitor-workspaces.lua`), for example
  when the glasses reconnect. xr-warp listens to Hyprland's event socket and moves them back.
- Super+Alt+Escape → `xr-warp --stop`, added to `~/.config/hypr/bindings.lua`.

### 2. The canvas and free windows
- Canvas monitors around the screens; a window sent there floats at the spot you were looking at.
- "Send to glasses" for the active window (keybind, and in metaspace), remembered by window class and
  title (Spotify, a YouTube tab) in `~/.config/xr-warp/space.json`, so it comes back where you left it.
- Cursor: Hyprland draws it into the captured monitor; on a seam it shows on both sides, as on a desk.

### 3. Metaspace
- Hold Super+Alt (a press bind starts it, a release bind ends it, both through `xr-warp` IPC).
- The view pulls back (a smooth ~200 ms dolly out, the sphere seen from behind its centre) so the whole
  space fits; things you point at lift slightly and show a thin outline and their name.
- xr-warp takes the pointer (a full-screen input surface on the canvas) and moves things itself:
  drag a window or screen to move it (screens move by re-positioning their monitor; windows by
  `movewindowpixel`), drag a corner to resize, scroll to bring nearer or further (size), a small "+"
  to add a screen. Release Super+Alt to drop back in, centred where you look.
- Drawn in the renderer: soft rounded corners, a hairline outline, light text on dark glass. No chrome
  when you're not in metaspace.

### 4. Persistence and the bar
- `space.json`: screens (size, place), pinned windows (rule, place, size). The bar plugin shows the mode
  and offers Stop / Recenter / Metaspace.

## Risks

- **Host render not yet seen working on Linux** (records reach the cable intact, glasses don't take them;
  see the 2026-12-02 investigation: refresh rate fixed, wearing state to confirm). Without it, xr-warp's
  own head tracking still keeps things in place, with more lag. Everything above works either way.
- A big canvas costs GPU time; Hyprland only redraws what changed, and xr-warp only copies changed
  monitors. Size it to what's used (grow it in metaspace), not 360°.
- Never strand you on black monitors: restore paths above, plus the covers belong to the xr-warp process
  (they vanish if it dies), plus the escape bind works without xr-warp running.
