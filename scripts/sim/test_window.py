#!/usr/bin/env python3
"""A window in the space, end to end through the plugin: clicked on its screen (the click goes back
to Hyprland), sent into the space (hidden workspace, its own capture, still drawing), then pointed
at, clicked and scrolled there (through the plugin), and taken back out."""
import sys, time
from sim import ctl, state, hypr, probe, probe_log, steer

fails = []
def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        fails.append(what)

def log_since(name, n):
    return probe_log(name)[n:]

def has(lines, word):
    return any(word in l for l in lines)

def move_to_screen(name, u=0.5, v=0.5):
    m = [m for m in hypr("monitors", j=True) if m["name"] == name][0]
    w, h = m["width"] / m["scale"], m["height"] / m["scale"]
    hypr("eval", f"hl.dispatch(hl.dsp.cursor.move({{ x = {int(m['x'] + w * u)}, y = {int(m['y'] + h * v)} }}))")
    time.sleep(0.7)  # the desk picks up a cursor moved by something else after 300 ms still

def client(address):
    return next((c for c in hypr("clients", j=True) if c["address"] == address), None)

NAME = f"WIN{int(time.time()) % 10000}"
hypr("eval", 'hl.dispatch(hl.dsp.focus({ monitor = "SIM-B" }))')
c = probe(NAME)
addr = c["address"]
time.sleep(1.0)
print(f"probe {NAME} at {addr} on {c['monitor']}")

# 1. On its screen: a click goes back to Hyprland and reaches it.
c = client(addr)
hypr("eval", f"hl.dispatch(hl.dsp.cursor.move({{ x = {c['at'][0] + c['size'][0] // 2}, y = {c['at'][1] + c['size'][1] // 2} }}))")
time.sleep(0.7)  # the desk picks up a cursor moved by something else after 300 ms still
n = len(probe_log(NAME))
ctl("mouse move 3 3")
time.sleep(0.2)
ctl("mouse click")
time.sleep(0.4)
got = log_since(NAME, n)
check(state()["mode"] == "Use", "on SIM-B: Hyprland's cursor (mode Use)")
check(has(got, "press button=1"), "a click on its screen reaches the window (through Hyprland)")

# 2. Into the space.
hypr("eval", f'hl.dispatch(hl.dsp.focus({{ window = "address:{addr}" }}))')
time.sleep(0.2)
print("send:", ctl("send"))
time.sleep(2.0)
c = client(addr)
check(c is not None and c["workspace"]["name"] == "special:xrspace", f"on the hidden space workspace ({c and c['workspace']['name']})")
check(c is not None and c["floating"], "floating there")
s = state()
it = next((i for i in s["items"] if i.get("address") == addr), None)
check(it is not None and it["display"] == f"window:{addr}", f"its item captures the window itself ({it and it['display']})")
check(it is not None and it["live"], "its item is live")
keep = hypr("xrwarp", "keepalive", "list")
check(addr in keep, f"kept drawing by the plugin ({keep})")
cap = state().get("captures", {}).get(f"window:{addr}")
time.sleep(1.0)
cap2 = state().get("captures", {}).get(f"window:{addr}")
check(cap2 is not None and cap2["frames"] > 0, f"its capture gets frames ({cap2})")
check(cap is not None and cap2 is not None and cap2["frames"] > cap["frames"], "and keeps getting them, hidden")
check(cap2 is not None and cap2["size"] == [1280, 800], f"at the window's own size ({cap2 and cap2['size']})")
n = len(probe_log(NAME))
time.sleep(1.5)
fps = [l for l in log_since(NAME, n) if " fps " in l]
check(bool(fps) and float(fps[-1].split()[-1]) > 20, f"still drawing hidden ({fps[-1] if fps else 'no frames'})")

# 3. Pointed at in the space: its input through the plugin.
if it:
    s = steer(it["yaw"], it["pitch"])
    check(s["mode"] == "Use", f"over it in the space: not arranging (mode {s['mode']})")
    st = hypr("xrwarp", "state")
    check(st.startswith(f"pointer {addr}") or f"pointer 0x{addr}" in st or addr.replace("0x", "") in st.split("|")[0], f"the plugin's pointer is on it ({st.split('|')[0].strip()})")
    n = len(probe_log(NAME))
    ctl("mouse move 4 2")
    time.sleep(0.2)
    ctl("mouse click")
    time.sleep(0.3)
    ctl("mouse wheel 1")
    time.sleep(0.4)
    got = log_since(NAME, n)
    check(has(got, "motion"), "motion reaches it")
    check(has(got, "press button=1"), "a click reaches it")
    check(has(got, "scroll"), "the wheel reaches it")
    cur = hypr("cursorpos")
    check(cur.endswith("20400") or ", 20400" in cur or "20400" in cur, f"Hyprland's cursor parked meanwhile ({cur})")
    # Off it again: the pointer leaves.
    s = steer(it["yaw"], it["pitch"] + it.get("height_deg", 25) + 15)
    st = hypr("xrwarp", "state")
    check(st.startswith("pointer -"), f"off it: the plugin's pointer left ({st.split('|')[0].strip()})")

# 4. Out again: back on a workspace, nothing kept.
hypr("eval", f'hl.dispatch(hl.dsp.focus({{ window = "address:{addr}" }}))')
time.sleep(0.2)
print("send:", ctl("send"))
time.sleep(1.5)
c = client(addr)
check(c is not None and not c["workspace"]["name"].startswith("special:"), f"back on a workspace ({c and c['workspace']['name']})")
check(addr not in hypr("xrwarp", "keepalive", "list"), "no longer kept by the plugin")

print("\n" + ("all passed" if not fails else f"{len(fails)} failed"))
sys.exit(1 if fails else 0)
