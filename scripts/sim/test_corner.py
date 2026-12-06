#!/usr/bin/env python3
"""A screen's corners resize it, grabbed from just outside: the cursor there is the desk's (not the
screen's), a press starts the resize, a drag outward makes it bigger, inward smaller."""
import sys, time
from sim import ctl, state, steer

fails = []
def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)

def item(name):
    return next(i for i in state()["items"] if i["name"] == name)

NAME = "SIM-B"
for k, label in enumerate(["top-left", "top-right", "bottom-left", "bottom-right"]):
    b = item(NAME)
    cy, cp = b["corners"][k]
    sy = 1 if k & 1 else -1  # outward, yaw
    sp = -1 if k >> 1 else 1  # outward, pitch
    s = steer(cy + sy * 0.25, cp + sp * 0.25)
    check(s["mode"] == "Space", f"{label}: just outside, the cursor is the desk's (mode {s['mode']})")
    check(s["corner_hit"] is not None and s["corner_hit"][1] == k, f"{label}: on the corner ({s['corner_hit']})")
    w0 = b["width"]
    ctl("mouse down")
    time.sleep(0.1)
    check("Resize" in state()["drag"], f"{label}: a press starts a resize ({state()['drag']})")
    # Outward (mouse right is +yaw, mouse down is -pitch), then let go.
    for _ in range(10):
        ctl(f"mouse move {sy * 8} {-sp * 8}")
        time.sleep(0.02)
    ctl("mouse up")
    time.sleep(0.3)
    w1 = item(NAME)["width"]
    check(w1 > w0 + 0.5, f"{label}: dragged outward, bigger ({w0:.1f}° -> {w1:.1f}°)")

print("\n" + ("all passed" if not fails else f"{len(fails)} failed"))
sys.exit(1 if fails else 0)
