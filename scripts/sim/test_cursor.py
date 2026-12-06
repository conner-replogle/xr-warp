#!/usr/bin/env python3
"""The cursor goes straight across the gap between two screens: never jumps, Hyprland's cursor on a
screen exactly where ours is, parked (hidden) in the gap."""
import sys, time
from sim import ctl, state, cursor, hypr

def move_to_screen(name, u=0.5, v=0.5):
    m = [m for m in hypr("monitors", j=True) if m["name"] == name][0]
    w, h = m["width"] / m["scale"], m["height"] / m["scale"]
    x, y = int(m["x"] + w * u), int(m["y"] + h * v)
    hypr("eval", f"hl.dispatch(hl.dsp.cursor.move({{ x = {x}, y = {y} }}))")
    time.sleep(0.7)  # the desk picks up a cursor moved by something else after 300 ms still
    return x, y

fails = []
def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)

start = move_to_screen("SIM-A", 0.9, 0.5)
s = state()
check(s["owned_mouse"], "the simulated mouse is the desk's")
check(s["mode"] == "Use", f"on a screen after the resync (mode {s['mode']})")
yaw0 = s["cursor"][0]
rows = []
# Across, until a few steps onto SIM-B (the gap's degrees a point depend on the space's scale).
arrived = 0
for i in range(80):
    ctl("mouse move 10 0")
    time.sleep(0.03)
    s = state()
    rows.append((i, s["cursor"][0], s["mode"], cursor()))
    if s["mode"] == "Use" and rows[-1][3][0] >= 1707 and any(r[2] == "Space" for r in rows):
        arrived += 1
        if arrived == 3:
            break
prev = yaw0
steps = []
for i, yaw, mode, (x, y) in rows:
    steps.append(yaw - prev)
    print(f"{i:2} yaw {yaw:8.3f} (+{yaw - prev:.3f})  {mode:5}  hypr {x:7.1f},{y:7.1f}")
    prev = yaw
check(min(steps) > 0 and max(steps) < 2 * min(steps), f"no jump: steps between {min(steps):.3f} and {max(steps):.3f} degrees")
on = [r for r in rows if r[2] == "Use"]
dx = [b[3][0] - a[3][0] for a, b in zip(on, on[1:]) if (a[3][0] < 1707) == (b[3][0] < 1707)]
check(all(abs(d - 10) <= 1 for d in dx), f"on a screen, 10 points of mouse are 10 of the screen's (got {sorted(set(round(d) for d in dx))})")
modes = [r[2] for r in rows]
check("Space" in modes, "went out into the gap")
check(modes[-1] == "Use", "came onto the next screen")
on_b = [r for r in rows if r[2] == "Use" and r[3][0] >= 1707]
check(bool(on_b), "Hyprland's cursor is on SIM-B after the gap")
parked = [r for r in rows if r[2] == "Space"]
check(all(r[3][1] >= 20000 for r in parked), "Hyprland's cursor parked off the screens while in the gap")
sys.exit(1 if fails else 0)
