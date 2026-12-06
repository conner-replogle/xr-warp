# xr-warp: the glasses as your desk

Where this is going: while xr-warp runs, your real monitors go dark and everything moves into the glasses.
Straight ahead is a screen like the monitor you had there; around it, more screens and single windows
(Spotify, YouTube) wherever you put them, with black space between. The mouse goes from one to the next
the way you'd expect, diagonals included; off an edge with nothing close beyond, it goes out into the
space, where handles show as it nears a screen (move, resize, take out, options, add beside). No modes,
no keys: clean, quiet, Apple-like.

Decided (2026-12-02):

| | |
|---|---|
| Trigger | Starting xr-warp (bar switch or command); stopping it brings everything back |
| Real monitors meanwhile | On and mirrored in the glasses (default, 2026-12-02: glasses mode lost apps to Omarchy's per-monitor workspaces); `--glasses-mode` darkens them |
| Screens at the start | Mirror the real monitors: same size, placed as on the desk, their workspaces moved over unchanged |
| Arranging | Mouse only (2026-12-02): the cursor goes out into the space at an edge, handles show on approach; no arrange mode. Super+Alt+Q still takes the cursor out where you look |
| Standalone windows | One hidden `XR-STAGE` output, windows floating on it with gaps, each cropped out of its capture (2026-12-02; was one headless output per window) |
| Escape | Super+Alt+Escape stops xr-warp and puts everything back, even if xr-warp died |

## The model (from xreal-spatial-desk)

Everything in the space is an **item**: a flat (or side-to-side curved) panel at a yaw and pitch, so
many degrees wide, its height from its output's aspect. Each item is its own Hyprland output, so
Hyprland does focus, tiling and keyboard, and xr-warp does the placing:

- **Monitor**: a twin `XR-<name>` of a real monitor, with that monitor's workspaces.
- **Window**: one app on its own headless output `XR-W-n`, held fullscreen (internal 2, client 0) on
  a workspace with no gaps, border or rounding (a Lua workspace rule). When a bar layer comes up over
  it, it is re-fullscreened.
- **Virtual monitor**: `XR-V-n`, an extra screen that tiles like any monitor.

The outputs are parked in a row in Hyprland's layout, 1000 px apart, so the cursor can't cross
between them by itself. Each frame, xr-warp checks whether the cursor has reached an edge. If it has,
xr-warp finds the item you'd reach by going that way on the sphere (`Space::cross`), then focuses
that output and warps the cursor to the matching point there.

A crossing only happens when what it lands on is within 3° of where the cursor left; otherwise the
cursor goes out into the space: a transparent overlay on the glasses' output locks the pointer and reads
relative motion (not the keyboard), and xr-warp draws its own cursor and handles on the sphere. Onto a
screen's content (0.3° in), and the real cursor is put there.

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

### 2. The spatial desk — built 2026-12-02 (tested in a spare Hyprland; not yet with the glasses)
Built: `space` (items, surfaces, crossing, snapping, clearing overlaps, layout file), `desk`, `displays`
(Hyprland worker), `arrange_input`, `ui` (sprites).

- Window displays: Super+Alt+P sends the active window in or out. Empty displays stay until a window
  fills them.
- Virtual monitors: M, or the menu.
- Pull out (toolbar or the ••• menu), then drag a window out of a screen onto its own place.
- In the space: the bar under a screen moves it, corners resize, ✕ takes out, ••• for options, + adds a
  monitor beside; the toolbar adds, pulls out, moves all, centres and levels; the wheel sizes.
- The layout is kept in `~/.local/state/xr-warp/layout.json`. Windows come back by class.

Not yet checked:

- the bar re-fullscreen with the real Omarchy bar;
- a real mouse's relative motion (tests went through `ctl ev`);
- everything in the glasses themselves.

Next:

- item turn, tilt and roll (upstream has them);
- saved layouts;
- popups reaching outside a window display.

## Risks

- **Host render not yet seen working on Linux** (records reach the cable intact, glasses don't take them;
  see the 2026-12-02 investigation: refresh rate fixed, wearing state to confirm). Without it, xr-warp's
  own head tracking still keeps things in place, with more lag. Everything above works either way.
- Every item is an output Hyprland renders and xr-warp captures; Hyprland only redraws what changed,
  and xr-warp only copies changed outputs.
- Never strand you on black monitors: restore paths above, plus the covers belong to the xr-warp process
  (they vanish if it dies), plus the escape bind works without xr-warp running.
