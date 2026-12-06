#!/usr/bin/env python3
# Test client for the xrwarp plugin: logs pointer/key/scroll events, popover menu, frame rate.
import sys, time
import gi
gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
from gi.repository import Gtk, Gdk, GLib

name = sys.argv[1] if len(sys.argv) > 1 else "probe"

def log(*a):
    print(f"[{name} {time.monotonic():.3f}]", *a, flush=True)

app = Gtk.Application(application_id=f"xr.probe.{name}")

def on_activate(app):
    win = Gtk.ApplicationWindow(application=app, title=name)
    win.set_default_size(500, 400)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    mb = Gtk.MenuButton(label="Menu")
    pop = Gtk.Popover()
    pbtn = Gtk.Button(label="Popover item")
    pbtn.connect("clicked", lambda *_: log("POPOVER ITEM CLICKED"))
    pop.set_child(pbtn)
    mb.set_popover(pop)
    pop.connect("show", lambda *_: log("popover shown"))
    pop.connect("closed", lambda *_: log("popover closed"))
    box.append(mb)
    area = Gtk.DrawingArea()
    # A colour of its own and its name, so it can be told apart in screenshots.
    hue = (sum(map(ord, name)) * 47 % 360) / 360.0
    import colorsys
    rgb = colorsys.hsv_to_rgb(hue, 0.6, 0.85)
    def draw(a, cr, w, h):
        cr.set_source_rgb(*rgb)
        cr.paint()
        cr.set_source_rgb(0, 0, 0)
        cr.set_font_size(min(w, h) / 6)
        cr.move_to(w * 0.1, h * 0.55)
        cr.show_text(name)
    area.set_draw_func(draw)
    area.set_vexpand(True)
    area.set_focusable(True)
    box.append(area)
    win.set_child(box)

    m = Gtk.EventControllerMotion()
    m.connect("enter", lambda c, x, y: log(f"enter {x:.1f},{y:.1f}"))
    m.connect("leave", lambda c: log("leave"))
    last = [0.0]
    def motion(c, x, y):
        now = time.monotonic()
        if now - last[0] > 0.2:
            log(f"motion {x:.1f},{y:.1f}")
            last[0] = now
    m.connect("motion", motion)
    win.add_controller(m)

    cl = Gtk.GestureClick(button=0)
    cl.connect("pressed", lambda g, n, x, y: log(f"press button={g.get_current_button()} {x:.1f},{y:.1f}"))
    cl.connect("released", lambda g, n, x, y: log(f"release button={g.get_current_button()} {x:.1f},{y:.1f}"))
    area.add_controller(cl)

    sc = Gtk.EventControllerScroll(flags=Gtk.EventControllerScrollFlags.BOTH_AXES)
    sc.connect("scroll", lambda c, dx, dy: log(f"scroll {dx},{dy} unit={c.get_unit()}") or True)
    area.add_controller(sc)

    k = Gtk.EventControllerKey()
    k.connect("key-pressed", lambda c, kv, kc, st: log(f"key {Gdk.keyval_name(kv)}") or False)
    win.add_controller(k)
    win.connect("notify::is-active", lambda w, p: log(f"active={w.is_active()}"))

    frames = [0, time.monotonic()]
    def tick(widget, clock):
        frames[0] += 1
        area.queue_draw()
        return True
    area.add_tick_callback(tick)
    def report():
        now = time.monotonic()
        log(f"fps {frames[0] / (now - frames[1]):.1f}")
        frames[0] = 0
        frames[1] = now
        return True
    GLib.timeout_add(1000, report)

    def realized(*_):
        surf = win.get_surface()
        surf.connect("notify::state", lambda s, p: log(f"toplevel state {s.get_state()}"))
    win.connect("realize", realized)
    win.present()

app.connect("activate", on_activate)
app.run([])
