#!/usr/bin/env python3
"""The simulation: xr-warp against a nested Hyprland, no glasses, no real mouse.

    sim.py up                  nested Hyprland (in the everywhere desktop's compositor), two fake monitors,
                               the xrwarp plugin; prints the env to run xr-warp with
    sim.py env                 that env (eval it, or give it to xr-warp: see README)
    sim.py hypr ARGS...        hyprctl on the nested Hyprland
    sim.py ctl CMD...          a command to the simulated xr-warp (mouse move 10 0, state, look 0 0, ...)
    sim.py snap NAME           screenshot of each output into $XR_SIM/NAME-<output>.png
    sim.py probe NAME [WS]     a test window that logs every event it gets ($XR_SIM/probe-NAME.log)
    sim.py down                stop it all

Everything lives in $XR_SIM (default $XDG_RUNTIME_DIR/xs: short, for socket paths): the nested Hyprland's runtime dir
(its sockets), xr-warp's state and status. The user's session is never touched.
Long-running pieces (the nested Hyprland, xr-warp) are started by the caller (everywhere processes);
`up` only prepares and checks.
"""
import json, os, socket, subprocess, sys, time, glob

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BASE_RUNTIME = os.environ.get("XR_SIM_PARENT_RUNTIME", f"/run/user/{os.getuid()}")
SIM = os.environ.get("XR_SIM", os.path.join(BASE_RUNTIME, "xs"))
RUN = os.path.join(SIM, "run")
STATE = os.path.join(SIM, "state")
PLUGIN = os.path.join(ROOT, "hypr-plugin", "xrwarp.so")


def parent_display():
    """The compositor the nested Hyprland opens its window in: the everywhere desktop's (CLAUDE-1)."""
    if os.environ.get("XR_SIM_PARENT"):
        return os.environ["XR_SIM_PARENT"]
    for d in glob.glob(f"{BASE_RUNTIME}/hypr/*/hyprland.lock"):
        sig = os.path.basename(os.path.dirname(d))
        try:
            out = subprocess.run(["hyprctl", "-j", "monitors"], env={**os.environ, "XDG_RUNTIME_DIR": BASE_RUNTIME, "HYPRLAND_INSTANCE_SIGNATURE": sig}, capture_output=True, text=True, timeout=2).stdout
            if any(m["name"].startswith("CLAUDE") for m in json.loads(out)):
                return os.path.join(BASE_RUNTIME, open(d).read().split()[1])
        except Exception:
            pass
    sys.exit("no everywhere desktop compositor found (set XR_SIM_PARENT to a Wayland socket path)")


def env():
    """The environment of the simulation's processes (nested Hyprland's clients, xr-warp)."""
    e = {k: v for k, v in os.environ.items() if k not in ("HYPRLAND_INSTANCE_SIGNATURE", "WAYLAND_DISPLAY", "DISPLAY")}
    e["XDG_RUNTIME_DIR"] = RUN
    e["XDG_STATE_HOME"] = STATE
    sig = instance()
    if sig:
        e["HYPRLAND_INSTANCE_SIGNATURE"] = sig
        lock = open(os.path.join(RUN, "hypr", sig, "hyprland.lock")).read().split()
        e["WAYLAND_DISPLAY"] = lock[1]
    e["XR_WARP_SIM_MOUSE"] = "1"
    return e


def instance():
    locks = sorted(glob.glob(os.path.join(RUN, "hypr", "*", "hyprland.lock")), key=os.path.getmtime)
    return os.path.basename(os.path.dirname(locks[-1])) if locks else None


def hypr(*args, j=False):
    a = ["hyprctl"] + (["-j"] if j else []) + list(args)
    out = subprocess.run(a, env=env(), capture_output=True, text=True, timeout=5).stdout
    return json.loads(out) if j else out.strip()


def ctl(cmd, timeout=5.0):
    path = os.path.join(RUN, "xr-warp", "ctl.sock")
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
    s.connect(path)
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        b = s.recv(65536)
        if not b:
            break
        data += b
    return data.decode().strip()


def state():
    return json.loads(ctl("state"))


def cursor():
    x, y = hypr("cursorpos").split(",")
    return float(x), float(y)


def snap(name):
    paths = []
    for m in hypr("monitors", j=True):
        p = os.path.join(SIM, f"{name}-{m['name']}.png")
        subprocess.run(["grim", "-o", m["name"], p], env=env(), check=False)
        paths.append(p)
    return paths


def steer(yaw, pitch, tries=12):
    """Our cursor to (yaw, pitch), by mouse motion only (as a hand would)."""
    for _ in range(tries):
        s = state()
        cy, cp = s["cursor"]
        dy, dp = yaw - cy, pitch - cp
        if abs(dy) < 0.05 and abs(dp) < 0.05:
            return s
        k = 0.025  # degrees a point, about; repeated until there
        dx, ddy = dy / k, -dp / k
        n = max(1, int(max(abs(dx), abs(ddy)) / 40))
        for _ in range(n):
            ctl(f"mouse move {dx / n:.2f} {ddy / n:.2f}")
            time.sleep(0.01)
        time.sleep(0.05)
    return state()


def probe(name, ws=None):
    log = os.path.join(SIM, f"probe-{name}.log")
    cmd = f"python3 {HERE}/probe.py {name} > {log} 2>&1"
    if ws is not None:
        hypr("dispatch", "workspace", str(ws))
    subprocess.Popen(["sh", "-c", cmd], env=env(), start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(50):
        c = [c for c in hypr("clients", j=True) if c.get("title") == name]
        if c:
            return c[0]
        time.sleep(0.1)
    raise RuntimeError(f"probe {name} didn't open")


def probe_log(name):
    try:
        return open(os.path.join(SIM, f"probe-{name}.log")).read().splitlines()
    except FileNotFoundError:
        return []


def up():
    """After the nested Hyprland runs: the fake monitors and the plugin."""
    for _ in range(100):
        if instance():
            break
        time.sleep(0.1)
    else:
        sys.exit(f"no nested Hyprland in {RUN}: start it first (see README: Simulation)")
    time.sleep(0.5)
    for name in ("SIM-A", "SIM-B"):
        if not any(m["name"] == name for m in hypr("monitors", j=True)):
            print(hypr("output", "create", "headless", name))
    if os.path.exists(PLUGIN):
        print("plugin:", hypr("plugin", "load", PLUGIN))
    print(json.dumps([(m["name"], m["x"], m["y"], m["width"], m["height"], m["scale"]) for m in hypr("monitors", j=True)]))


def nested_cmd():
    os.makedirs(RUN, mode=0o700, exist_ok=True)
    os.makedirs(STATE, exist_ok=True)
    e = f"env -u HYPRLAND_INSTANCE_SIGNATURE -u DISPLAY XDG_RUNTIME_DIR={RUN} WAYLAND_DISPLAY={parent_display()}"
    return f"{e} Hyprland -c {HERE}/hyprland.lua"


if __name__ == "__main__":
    a = sys.argv[1:]
    if not a:
        sys.exit(__doc__)
    if a[0] == "nested-cmd":
        print(nested_cmd())
    elif a[0] == "up":
        up()
    elif a[0] == "env":
        print(" ".join(f"{k}={v}" for k, v in env().items() if k in ("XDG_RUNTIME_DIR", "XDG_STATE_HOME", "HYPRLAND_INSTANCE_SIGNATURE", "WAYLAND_DISPLAY", "XR_WARP_SIM_MOUSE")))
    elif a[0] == "hypr":
        print(hypr(*a[1:]))
    elif a[0] == "ctl":
        print(ctl(" ".join(a[1:])))
    elif a[0] == "snap":
        print("\n".join(snap(a[1] if len(a) > 1 else "snap")))
    elif a[0] == "probe":
        print(probe(a[1], a[2] if len(a) > 2 else None)["address"])
    elif a[0] == "down":
        for sig in glob.glob(os.path.join(RUN, "hypr", "*")):
            subprocess.run(["hyprctl", "eval", "hl.dispatch(hl.dsp.exit())"], env={**env(), "HYPRLAND_INSTANCE_SIGNATURE": os.path.basename(sig)}, capture_output=True)
    else:
        sys.exit(__doc__)
