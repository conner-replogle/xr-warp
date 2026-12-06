#!/usr/bin/env python3
"""The plugin gives the mouse back: a client that took it (capture on) and went silent loses it after
1.5 s, and one that disconnects loses it at once. Run with xr-warp stopped (it would hold the mouse)."""
import os, socket, sys, time
from sim import hypr

fails = []
def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)

def cursor():
    x, y = hypr("cursorpos").split(",")
    return float(x), float(y)

def fake_move(dx):
    hypr("xrwarp", "fake", "move", str(dx), "0")
    time.sleep(0.1)

path = hypr("xrwarp", "ping").split("socket ")[-1].strip()
m = next(m for m in hypr("monitors", j=True) if m["name"] == "SIM-B")
hypr("eval", f"hl.dispatch(hl.dsp.cursor.move({{ x = {m['x'] + 400}, y = {m['y'] + 400} }}))")
time.sleep(0.2)
check("capture off" in hypr("xrwarp", "state"), "nobody has the mouse to start with (xr-warp stopped)")

s = socket.socket(socket.AF_UNIX)
s.connect(path)
s.sendall(b"capture on\n")
time.sleep(0.1)
check("capture on" in hypr("xrwarp", "state"), "a client takes it")
before = cursor()
fake_move(40)
check(cursor() == before, f"held: motion doesn't move Hyprland's cursor ({before} -> {cursor()})")
s.settimeout(0.5)
got = s.recv(4096).decode()
check("m 40" in got, f"held: the client gets the motion ({got.strip()!r})")

time.sleep(1.7)
check("capture silent" in hypr("xrwarp", "state"), "silent 1.5 s: the plugin stops holding it")
before = cursor()
fake_move(40)
after = cursor()
check(after[0] - before[0] == 40, f"silent: the mouse is Hyprland's again ({before} -> {after})")

s.sendall(b"beat\n")
time.sleep(0.1)
before = cursor()
fake_move(40)
check(cursor() == before, "heard again: held again")

s.close()
time.sleep(0.2)
check("capture off" in hypr("xrwarp", "state"), "disconnected: let go at once")
before = cursor()
fake_move(40)
after = cursor()
check(after[0] - before[0] == 40, f"disconnected: the mouse is Hyprland's ({before} -> {after})")

print("\n" + ("all passed" if not fails else f"{len(fails)} failed"))
sys.exit(1 if fails else 0)
