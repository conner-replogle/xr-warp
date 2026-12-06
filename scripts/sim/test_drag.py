#!/usr/bin/env python3
"""Dragging inside a window on a screen (a right-drag to turn a 3D view, a left-drag to select): the
window gets the motion while the button is held, as it happens, not all at once when it's let go."""
import sys, time
from sim import hypr, probe, probe_log, ctl

fails = []
def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)

hypr("eval", 'hl.dispatch(hl.dsp.focus({ monitor = "SIM-B" }))')
name = f"D{int(time.time()) % 10000}"
c = probe(name)
time.sleep(1.0)
c = next(x for x in hypr("clients", j=True) if x["address"] == c["address"])
hypr("eval", f"hl.dispatch(hl.dsp.cursor.move({{ x = {c['at'][0] + c['size'][0] // 3}, y = {c['at'][1] + c['size'][1] // 2} }}))")
time.sleep(0.7)  # the desk picks up a cursor moved by something else after 300 ms still

for button, label in [(273, "right"), (272, "left")]:
    n = len(probe_log(name))
    ctl(f"mouse down {button}")
    time.sleep(0.1)
    for _ in range(8):
        ctl("mouse move 12 4")
        time.sleep(0.25)  # the probe logs motion at most every 0.2 s
    held = [l for l in probe_log(name)[n:] if " motion " in l]
    ctl(f"mouse up {button}")
    time.sleep(0.3)
    got = [l for l in probe_log(name)[n:] if "fps" not in l]
    code = 3 if button == 273 else 1
    check(any(f"press button={code}" in l for l in got), f"{label}: the press reaches it")
    check(len(held) >= 6, f"{label}: motion arrives while held ({len(held)} of 8 moves seen before letting go)")
    check(any(f"release button={code}" in l for l in got), f"{label}: the release reaches it")

hypr("eval", f'hl.dispatch(hl.dsp.window.close({{ window = "address:{c["address"]}" }}))')
print("\n" + ("all passed" if not fails else f"{len(fails)} failed"))
sys.exit(1 if fails else 0)
