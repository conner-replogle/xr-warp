#!/usr/bin/env python3
"""The keyboard goes where you are: out in the space (off every screen) it stays with the window you
were in, and Hyprland's focused monitor doesn't move to the parking spot; hovering a window in the
space gives it the keyboard; back on a screen, Hyprland has it again, even onto the very window
Hyprland had focused all along."""
import sys, time
from sim import hypr, probe, probe_log, ctl, state, steer

fails = []
def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)

def active():
    return (hypr("activewindow", j=True) or {}).get("address")

def focused_monitor():
    return next(m["name"] for m in hypr("monitors", j=True) if m["focused"])

def plugin_keyboard():
    return hypr("xrwarp", "state").split("|")[1].strip()

def client(a):
    return next(x for x in hypr("clients", j=True) if x["address"] == a)

t = int(time.time()) % 10000
# Alone on its workspace (follow_mouse would focus any window passed on the way up).
for c in hypr("clients", j=True):
    if c["class"].startswith("xr.probe"):
        hypr("eval", f'hl.dispatch(hl.dsp.window.close({{ window = "address:{c["address"]}" }}))')
time.sleep(0.8)
hypr("eval", 'hl.dispatch(hl.dsp.focus({ monitor = "SIM-B" }))')
a = probe(f"FA{t}")["address"]
time.sleep(1.0)
c = client(a)
# Onto it by mouse motion (follow_mouse focuses it), from just inside its edge.
hypr("eval", f"hl.dispatch(hl.dsp.cursor.move({{ x = {c['at'][0] + 40}, y = {c['at'][1] + c['size'][1] // 2} }}))")
time.sleep(0.7)
for _ in range(10):
    ctl("mouse move 20 0")
    time.sleep(0.02)
ctl("mouse click")
time.sleep(0.3)
check(active() == a, "a window on SIM-B, clicked: it has the focus")

# Up off the screen, into the space.
for _ in range(120):
    ctl("mouse move 0 -20")
    time.sleep(0.01)
    if state()["mode"] == "Space":
        break
for _ in range(10):
    ctl("mouse move 0 -20")
time.sleep(0.3)
s = state()
check(s["mode"] == "Space", f"out in the space (mode {s['mode']})")
check(focused_monitor() == "SIM-B", f"Hyprland's focused monitor stays SIM-B ({focused_monitor()})")
check(active() == a, "the keyboard stays with the window you were in")

# A window in the space: hovering it gives it the keyboard.
w = probe(f"FW{t}")["address"]
time.sleep(0.8)
hypr("eval", f'hl.dispatch(hl.dsp.focus({{ window = "address:{w}" }}))')
time.sleep(0.2)
print("send:", ctl("send"))
time.sleep(2.0)
hypr("eval", f'hl.dispatch(hl.dsp.focus({{ window = "address:{a}" }}))')  # Hyprland's focus back on FA
time.sleep(0.3)
it = next(i for i in state()["items"] if i["address"] == w)
steer(it["yaw"], it["pitch"])
time.sleep(0.3)
check(plugin_keyboard() == f"keyboard {w}", f"hovering the space window gives it the keyboard ({plugin_keyboard()})")

# Back onto FA, which Hyprland had focused all along: the keyboard comes back.
c = client(a)
b = next(i for i in state()["items"] if i["name"] == "SIM-B")
steer(b["yaw"] - b["width"] / 4, b["pitch"])
time.sleep(0.3)
check(plugin_keyboard() == "keyboard -", f"back on a screen: the keyboard is Hyprland's again ({plugin_keyboard()})")
check(active() == a, "with the window under the cursor")

# Clean up.
for addr in (w, a):
    hypr("eval", f'hl.dispatch(hl.dsp.window.close({{ window = "address:{addr}" }}))')
print("\n" + ("all passed" if not fails else f"{len(fails)} failed"))
sys.exit(1 if fails else 0)
