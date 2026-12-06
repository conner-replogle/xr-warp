// xrwarp: a small Hyprland plugin that lets xr-warp talk to windows directly, whatever Hyprland's
// layout does with them. It only exposes primitives; every decision stays in xr-warp (Rust).
//
//   - a second, "virtual" pointer: enter/motion/button/axis straight to a window's surfaces (popups
//     and subsurfaces picked under the point), without moving Hyprland's cursor or its pointer focus
//   - seat keyboard focus to a window without raising it, moving it or switching workspaces
//   - keep-alive: frame callbacks (and no xdg "suspended") for windows nobody can see, so a toplevel
//     capture of them stays live
//   - events on socket2 (`xrwarp>>...`): Hyprland's own interactive move/resize start/end, and the
//     pointer buttons as Hyprland sees them (emitted only while a client is connected)
//   - a version/ping
//   - capture: the mouse for xr-warp. While a connection has said `capture on` (and keeps saying
//     something at least every 1.5 s), Hyprland's pointer motion, buttons and wheel go to it as
//     lines (`m dx dy`, `b code 1|0`, `w v|h delta v120`, `k mods`) instead of moving the cursor;
//     xr-warp answers with `warp x y`, `click code 1|0`, `scroll v|h delta v120` (or the window
//     ops above). Silent for 1.5 s, or gone: the mouse is Hyprland's again, untouched.
//
// Commands come in two ways, same grammar (see README.md):
//   - `hyprctl xrwarp <op> ...` (Hyprland's request socket, one connection per request)
//   - a persistent stream socket, $XDG_RUNTIME_DIR/hypr/<signature>/.xrwarp.sock: one op per line,
//     no reply for actions (only for queries and errors), for ~1000 motions/s.
//
// Everything here runs on Hyprland's main thread (its wl_event_loop), like the rest of Hyprland.

#define WLR_USE_UNSTABLE

#include <hyprland/src/plugins/PluginAPI.hpp>
#include <hyprland/src/Compositor.hpp>
#include <hyprland/src/desktop/view/Window.hpp>
#include <hyprland/src/desktop/view/Popup.hpp>
#include <hyprland/src/desktop/view/WLSurface.hpp>
#include <hyprland/src/desktop/state/WindowState.hpp>
#include <hyprland/src/desktop/state/FocusState.hpp>
#include <hyprland/src/desktop/state/GlobalWindowController.hpp>
#include <hyprland/src/desktop/Workspace.hpp>
#include <hyprland/src/managers/SeatManager.hpp>
#include <hyprland/src/managers/EventManager.hpp>
#include <hyprland/src/managers/XWaylandManager.hpp>
#include <hyprland/src/managers/input/InputManager.hpp>
#include <hyprland/src/protocols/core/Seat.hpp>
#include <hyprland/src/protocols/core/Compositor.hpp>
#include <hyprland/src/protocols/XDGShell.hpp>
#include <hyprland/src/render/Renderer.hpp>
#include <hyprland/src/output/Monitor.hpp>
#include <hyprland/src/state/MonitorState.hpp>
#include <hyprland/src/layout/LayoutManager.hpp>
#include <hyprland/src/layout/supplementary/DragController.hpp>
#include <hyprland/src/layout/target/Target.hpp>
#include <hyprland/src/event/EventBus.hpp>
#include <hyprland/src/helpers/time/Time.hpp>
#include <hyprland/src/pointer/PointerManager.hpp>
#include <hyprland/src/protocols/IdleNotify.hpp>
#include <hyprland/src/plugins/HookSystem.hpp>

#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <fcntl.h>
#include <algorithm>
#include <array>
#include <cerrno>
#include <charconv>
#include <cmath>
#include <cstring>
#include <format>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

// Bumped when the command/event grammar changes incompatibly. `ping` reports it.
static constexpr int         XRWARP_PROTOCOL = 4;
static constexpr const char* XRWARP_VERSION  = "0.4.0";
// The capturing connection silent this long: the mouse is Hyprland's again.
static constexpr int         CAPTURE_DEAD_MS = 1500;
// Keep-alive targets glasses refresh (60 Hz) instead of hammering 240 Hz desktop monitors.
static constexpr int         KEEP_TICK_MS    = 16;

static HANDLE                PHANDLE = nullptr;

// ------------------------------------------------------------------------------------------------
// state

struct SVirtualPointer {
    PHLWINDOWREF           window;
    WP<CWLSurfaceResource> surface; // the surface we last entered
    Vector2D               local;
    Vector2D               windowPoint; // last point, window-local
    std::vector<uint32_t>  held;        // buttons pressed through us
    // implicit grab while a button is held: motion keeps going to the pressed surface
    WP<CWLSurfaceResource> grabSurface;
    Vector2D               grabOffset; // window-local point minus surface-local point at press
};

struct SConn {
    int              fd  = -1;
    wl_event_source* src = nullptr;
    std::string      in;
};

struct SScopedFlag {
    bool& flag;
    explicit SScopedFlag(bool& f) : flag(f) { flag = true; }
    ~SScopedFlag() { flag = false; }
    SScopedFlag(const SScopedFlag&)            = delete;
    SScopedFlag& operator=(const SScopedFlag&) = delete;
};

struct SState {
    SVirtualPointer                ptr;

    PHLWINDOWREF                   kbWindow; // window we gave the seat keyboard to (not Hyprland's focus)

    std::vector<PHLWINDOWREF>      keep;
    wl_event_source*               tickTimer = nullptr;

    int                            listenFd  = -1;
    wl_event_source*               listenSrc = nullptr;
    std::string                    sockPath;
    std::vector<UP<SConn>>         conns;

    wl_event_source*               idle = nullptr;
    bool                           idleDrag = false, idleGrab = false, idleFocusFix = false;

    // Hyprland's drag (interactive move/resize)
    PHLWINDOWREF                   dragWindow;
    int                            dragMode = -1;

    // Hyprland's real pointer focus, as last seen (to give it back after a popup grab took it)
    WP<CWLSurfaceResource>         realFocus;
    WP<CSeatGrab>                  pendingGrab;
    Time::steady_tp                lastPress; // last button press sent through the virtual pointer

    PHLWINDOWREF                   focusFixWindow;

    // capture (the mouse for xr-warp)
    SConn*                         capturer = nullptr;
    Time::steady_tp                capturerHeard;
    Time::steady_tp                lastIdlePing;
    SConn*                         current  = nullptr; // the connection whose ops run now
    bool                           passing  = false;   // our own click/scroll going into Hyprland
    bool                           idleMods = false;
    uint32_t                       sentMods = 0;
    CFunctionHook*                 moveHook = nullptr;
    Vector2D                       lastUnaccel; // the last captured motion's, for `to`
    WP<IPointer>                   lastDevice;

    CHyprSignalListener            lMove, lButton, lActive, lPtrFocus, lCapAxis, lKey;
    SP<SHyprCtlCommand>            cmd;
};

static SState* g = nullptr;

// ------------------------------------------------------------------------------------------------
// helpers

static uint32_t nowMs() {
    return sc<uint32_t>(Time::millis(Time::steadyNow()));
}

static std::string addrOf(PHLWINDOW w) {
    return w ? std::format("0x{:x}", rc<uintptr_t>(w.get())) : std::string{};
}

static SP<CWLSurfaceResource> surfaceOf(PHLWINDOW w) {
    if (!w || !validMapped(w))
        return nullptr;
    auto wl = w->wlSurface();
    return wl ? wl->resource() : nullptr;
}

static bool parseDouble(std::string_view s, double& out) {
    if (s.empty())
        return false;
    auto [ptr, ec] = std::from_chars(s.data(), s.data() + s.size(), out);
    return ec == std::errc{} && ptr == s.data() + s.size() && std::isfinite(out);
}

static bool parseU32(std::string_view s, uint32_t& out) {
    if (s.empty())
        return false;
    int base = 10;
    if (s.size() > 2 && s[0] == '0' && (s[1] == 'x' || s[1] == 'X')) {
        base = 16;
        s.remove_prefix(2);
    }
    auto [ptr, ec] = std::from_chars(s.data(), s.data() + s.size(), out, base);
    return ec == std::errc{} && ptr == s.data() + s.size();
}

static bool parseI32(std::string_view s, int32_t& out) {
    if (s.empty())
        return false;
    auto [ptr, ec] = std::from_chars(s.data(), s.data() + s.size(), out, 10);
    return ec == std::errc{} && ptr == s.data() + s.size();
}

static PHLWINDOW windowFromAddr(std::string_view s) {
    if (s.starts_with("address:"))
        s.remove_prefix(8);
    if (s.starts_with("0x") || s.starts_with("0X"))
        s.remove_prefix(2);
    if (s.empty())
        return nullptr;
    uintptr_t a = 0;
    auto [ptr, ec] = std::from_chars(s.data(), s.data() + s.size(), a, 16);
    if (ec != std::errc{} || ptr != s.data() + s.size())
        return nullptr;
    // O(1) fast path for 1000 Hz pointer updates targeting the current window.
    if (auto cur = g->ptr.window.lock()) {
        if (rc<uintptr_t>(cur.get()) == a)
            return validMapped(cur) ? cur : nullptr;
    }
    for (auto const& w : Desktop::windowState()->windows()) {
        if (rc<uintptr_t>(w.get()) == a)
            return validMapped(w) ? w : nullptr;
    }
    return nullptr;
}

static void postEvent(const std::string& data) {
    if (g_pEventManager)
        g_pEventManager->postEvent(SHyprIPCEvent{.event = "xrwarp", .data = data});
}

template <typename Fn>
static void forEachPointer(SP<CWLSurfaceResource> s, Fn&& fn) {
    if (!s || !s->client() || !g_pSeatManager)
        return;
    auto seat = g_pSeatManager->seatResourceForClient(s->client());
    if (!seat)
        return;
    for (auto const& wp : seat->m_pointers) {
        auto p = wp.lock();
        if (p && p->good())
            fn(p);
    }
}

static void scheduleIdle();

// ------------------------------------------------------------------------------------------------
// surface picking: window-local point (relative to the window's layout position, i.e. the box
// `hyprctl clients` reports as at/size) -> the surface under it and the point in that surface

struct SPick {
    SP<CWLSurfaceResource> surface;
    Vector2D               local;
};

static SPick pick(PHLWINDOW w, const Vector2D& p) {
    auto root = surfaceOf(w);
    if (!root)
        return {};

    if (w->m_isX11)
        return {root, p * w->m_X11SurfaceScaledBy};

    const Vector2D global = w->position(Desktop::View::IGeometric::GEOMETRIC_CURRENT) + p;

    // popups (xdg_popup tree) first, topmost first
    if (w->m_popupHead) {
        auto popup = w->m_popupHead->at(global, true);
        if (popup && popup->wlSurface() && popup->wlSurface()->resource()) {
            auto       proot  = popup->wlSurface()->resource();
            const auto plocal = global - popup->coordsGlobal();
            auto [s, l]       = proot->at(plocal, true);
            if (s)
                return {s, l};
            return {proot, plocal};
        }
    }

    Vector2D geom = {};
    if (auto xdg = w->m_xdgSurface.lock())
        geom = xdg->m_current.geometry.pos();

    const Vector2D rootLocal = p + geom;
    auto [s, l]              = root->at(rootLocal, true);
    if (s)
        return {s, l};
    return {}; // outside every input region
}

// ------------------------------------------------------------------------------------------------
// virtual pointer

static bool realFocusIsClient(SP<CWLSurfaceResource> s) {
    auto r = g_pSeatManager->m_state.pointerFocusResource.lock();
    return r && s && r->client() == s->client();
}

static void vpLeave() {
    auto s = g->ptr.surface.lock();
    // don't take the pointer away from Hyprland's own focus if it is on the same client now
    if (s && !realFocusIsClient(s)) {
        forEachPointer(s, [](auto const& p) {
            p->sendLeave(); // releases any buttons still held on it
            p->sendFrame();
        });
    }
    g->ptr.surface.reset();
    g->ptr.held.clear();
    g->ptr.grabSurface.reset();
}

static std::string opPointer(PHLWINDOW w, const Vector2D& p) {
    auto& ptr = g->ptr;

    if (ptr.window.lock() != w) {
        vpLeave();
        ptr.window = w;
    }
    ptr.windowPoint = p;

    SP<CWLSurfaceResource> surf;
    Vector2D               local;
    if (!ptr.held.empty() && ptr.grabSurface) {
        surf  = ptr.grabSurface.lock();
        local = p - ptr.grabOffset;
    } else {
        auto pk = pick(w, p);
        surf    = pk.surface;
        local   = pk.local;
    }

    if (!surf) {
        if (ptr.surface || !ptr.held.empty() || ptr.grabSurface)
            vpLeave();
        return "";
    }

    auto old = ptr.surface.lock();
    if (old && old != surf && old->client() != surf->client())
        vpLeave();

    const auto T = nowMs();
    forEachPointer(surf, [&](auto const& r) {
        r->sendEnter(surf, local); // no-op if already entered there (a leave from Hyprland resets that)
        r->sendMotion(T, local);
        r->sendFrame();
    });
    ptr.surface = surf;
    ptr.local   = local;
    return "";
}

static std::string opButton(uint32_t button, bool pressed) {
    auto& ptr  = g->ptr;
    auto  surf = ptr.surface.lock();
    if (!surf)
        return "err button: no pointer target (send pointer first)";

    if (pressed) {
        // a click outside a popup grab ends it (as a real click would)
        auto grab = g_pSeatManager->m_seatGrab;
        if (grab && !grab->accepts(surf))
            g_pSeatManager->setGrab(nullptr);

        if (ptr.held.empty()) {
            ptr.grabSurface = surf;
            ptr.grabOffset  = ptr.windowPoint - ptr.local;
        }
        if (std::ranges::find(ptr.held, button) == ptr.held.end())
            ptr.held.push_back(button);
        g->lastPress = Time::steadyNow();
    } else {
        std::erase(ptr.held, button);
        if (ptr.held.empty())
            ptr.grabSurface.reset();
    }

    surf = ptr.surface.lock(); // setGrab(nullptr) may have refocused things; our surface still stands
    if (!surf)
        return "err button: target gone";

    const auto T = nowMs();
    forEachPointer(surf, [&](auto const& r) {
        r->sendEnter(surf, ptr.local);
        r->sendButton(T, button, pressed ? WL_POINTER_BUTTON_STATE_PRESSED : WL_POINTER_BUTTON_STATE_RELEASED);
        r->sendFrame();
    });
    return "";
}

static std::string opAxis(bool horizontal, double value, std::optional<int32_t> v120) {
    auto surf = g->ptr.surface.lock();
    if (!surf)
        return "err axis: no pointer target (send pointer first)";
    const auto axis     = horizontal ? WL_POINTER_AXIS_HORIZONTAL_SCROLL : WL_POINTER_AXIS_VERTICAL_SCROLL;
    const auto source   = v120 ? WL_POINTER_AXIS_SOURCE_WHEEL : WL_POINTER_AXIS_SOURCE_FINGER;
    const auto T        = nowMs();
    const int  discrete = v120 ? *v120 / 120 : 0;
    forEachPointer(surf, [&](auto const& r) {
        r->sendEnter(surf, g->ptr.local);
        r->sendAxisSource(source);
        r->sendAxisRelativeDirection(axis, WL_POINTER_AXIS_RELATIVE_DIRECTION_IDENTICAL);
        if (v120) {
            if (r->version() >= 8)
                r->sendAxisValue120(axis, *v120);
            else if (discrete != 0)
                r->sendAxisDiscrete(axis, discrete);
        }
        if (value == 0 && !v120)
            r->sendAxisStop(T, axis);
        else
            r->sendAxis(T, axis, value);
        r->sendFrame();
    });
    return "";
}

// A popup grab (xdg_popup.grab) that a click of ours started takes Hyprland's real pointer (and
// keyboard) focus. Give the real pointer back to whatever had it, and let that surface into the
// grab, so the next real click (on xr-warp's own surface) doesn't dismiss the popup.
static void adoptPendingGrab() {
    auto grab = g->pendingGrab.lock();
    g->pendingGrab.reset();
    if (!grab || grab != g_pSeatManager->m_seatGrab) {
        Log::logger->log(Log::DEBUG, "[xrwarp] popup grab already gone");
        return;
    }
    auto real = g->realFocus.lock();
    Log::logger->log(Log::DEBUG, "[xrwarp] adopting popup grab, real pointer focus back to {:x}", rc<uintptr_t>(real.get()));
    if (!real)
        return;
    grab->add(real);
    auto hl  = Desktop::View::CWLSurface::fromResource(real);
    auto box = hl ? hl->getSurfaceBoxGlobal() : std::nullopt;
    const Vector2D local = box ? g_pInputManager->getMouseCoordsInternal() - box->pos() : Vector2D{};
    g_pSeatManager->setPointerFocus(real, local);
}

static void onPointerFocusChange() {
    auto now  = g_pSeatManager->m_state.pointerFocus.lock();
    auto grab = g_pSeatManager->m_seatGrab;
    auto vs   = g->ptr.surface.lock();
    auto real = g->realFocus.lock();
    // (only right after a press of ours: a grab follows the click that opened the popup)
    const bool recentPress = Time::steadyNow() - g->lastPress < std::chrono::milliseconds(1500);
    if (grab && now && vs && recentPress && now->client() == vs->client() && (!real || real->client() != vs->client())) {
        // the virtual pointer's client grabbed the seat: defer, we're inside setGrab()
        Log::logger->log(Log::DEBUG, "[xrwarp] popup grab took the real pointer");
        g->pendingGrab = grab;
        g->idleGrab    = true;
        scheduleIdle();
        return;
    }
    g->realFocus = now;
}

// ------------------------------------------------------------------------------------------------
// keyboard

static std::string opKeyboard(PHLWINDOW w) {
    auto prev = g->kbWindow.lock();
    if (!w) {
        // give the keyboard back to Hyprland's focus
        g->kbWindow.reset();
        if (prev && prev != Desktop::focusState()->window()) {
            if (auto ps = surfaceOf(prev))
                g_pXWaylandManager->activateSurface(ps, false);
        }
        auto hs = Desktop::focusState()->surface();
        if (g_pSeatManager->m_state.keyboardFocus != hs)
            g_pSeatManager->setKeyboardFocus(hs);
        return "";
    }
    auto surf = surfaceOf(w);
    if (!surf)
        return "err keyboard: window has no surface";
    if (g_pSeatManager->m_seatGrab && !g_pSeatManager->m_seatGrab->accepts(surf))
        return "err keyboard: a popup grab holds the keyboard";
    if (prev && prev != w && prev != Desktop::focusState()->window()) {
        if (auto ps = surfaceOf(prev))
            g_pXWaylandManager->activateSurface(ps, false);
    }
    g->kbWindow = w;
    g_pSeatManager->setKeyboardFocus(surf);
    // looks focused to the app (xdg activated; X11 also gets focus + restack inside X only)
    g_pXWaylandManager->activateSurface(surf, true);
    return "";
}

static void onWindowActive(PHLWINDOW w) {
    auto ours = g->kbWindow.lock();
    if (!ours)
        return;
    // Hyprland decided focus itself: our override ends.
    g->kbWindow.reset();
    if (!g->conns.empty())
        postEvent("keyboardlost," + addrOf(ours));
    if (ours != w) {
        if (auto os = surfaceOf(ours))
            g_pXWaylandManager->activateSurface(os, false);
    }
    if (ours == w) {
        // Hyprland's rawSurfaceFocus() skips a surface that already has the seat keyboard, and so
        // never records it as its focus surface: redo it once we're out of its call.
        g->focusFixWindow = w;
        g->idleFocusFix   = true;
        scheduleIdle();
    }
}

static void fixFocus() {
    auto w = g->focusFixWindow.lock();
    g->focusFixWindow.reset();
    if (!w || Desktop::focusState()->window() != w)
        return;
    auto surf = surfaceOf(w);
    if (!surf || Desktop::focusState()->surface() == surf)
        return;
    g_pSeatManager->setKeyboardFocus(nullptr);
    Desktop::focusState()->rawSurfaceFocus(surf, w);
}

// ------------------------------------------------------------------------------------------------
// keep-alive

static bool kept(PHLWINDOW w) {
    return std::ranges::any_of(g->keep, [&](auto const& k) { return k.lock() == w; });
}

struct SFrameCtx {
    Time::steady_tp now;
    bool            fired = false;
};

static void fireTree(SP<CWLSurfaceResource> root, SFrameCtx* ctx) {
    if (!root)
        return;
    root->breadthfirst(
        [](SP<CWLSurfaceResource> s, const Vector2D&, void* data) {
            auto c = sc<SFrameCtx*>(data);
            if (!s->m_current.callbacks.empty()) {
                c->fired = true;
                s->frame(c->now);
            }
        },
        ctx);
}

static void keepTick() {
    std::erase_if(g->keep, [](auto const& w) { return !validMapped(w); });
    if (g->keep.empty())
        return;
    const auto now = Time::steadyNow();
    for (auto const& wr : g->keep) {
        auto w = wr.lock();
        if (!w)
            continue;
        w->setSuspended(false); // no-op unless Hyprland just suspended it
        // No size/move animations for windows in the space: each in-between size would restart
        // xr-warp's capture of it (its picture warping for a moment). Straight to the end.
        if (w->sizeAnimation()->isBeingAnimated() || w->positionAnimation()->isBeingAnimated())
            w->finishAnimation();
        if (!w->isHidden() && g_pHyprRenderer->shouldRenderWindow(w))
            continue; // on screen: Hyprland sends its frames

        SFrameCtx ctx{.now = now};
        fireTree(surfaceOf(w), &ctx);
        if (w->m_popupHead) {
            w->m_popupHead->breadthfirst(
                [](SP<Desktop::View::CPopup> p, void* data) {
                    if (p && p->m_mapped && p->wlSurface())
                        fireTree(p->wlSurface()->resource(), sc<SFrameCtx*>(data));
                },
                &ctx);
        }
        // the client is drawing: make its monitor commit, as that is when a toplevel capture of it
        // copies (Hyprland's screenshare does it on the window's monitor's commit). 1 px of damage.
        auto mon = w->m_monitor.lock();
        if (ctx.fired && mon)
            g_pHyprRenderer->damageBox(CBox{mon->m_position, {1, 1}});
    }
}

static int onTick(void*) {
    try {
        keepTick();
    } catch (std::exception& e) { Log::logger->log(Log::ERR, "[xrwarp] keep-alive: {}", e.what()); }
    if (g->tickTimer) {
        if (g->keep.empty()) {
            wl_event_source_remove(g->tickTimer);
            g->tickTimer = nullptr;
        } else
            wl_event_source_timer_update(g->tickTimer, KEEP_TICK_MS);
    }
    return 0;
}

static void startTick() {
    if (g->tickTimer || g->keep.empty())
        return;
    g->tickTimer = wl_event_loop_add_timer(g_pCompositor->m_wlEventLoop, onTick, nullptr);
    if (g->tickTimer)
        wl_event_source_timer_update(g->tickTimer, 1);
}

static void restoreSuspended(PHLWINDOW w) {
    if (validMapped(w))
        w->setSuspended(w->isHidden() || !w->m_workspace || !w->m_workspace->isVisible());
}

static std::string opKeep(std::string_view what, PHLWINDOW w) {
    if (what == "add") {
        if (!kept(w))
            g->keep.push_back(w);
        startTick();
        return "";
    }
    if (what == "remove") {
        std::erase_if(g->keep, [&](auto const& k) { return k.lock() == w || !k; });
        restoreSuspended(w);
        return "";
    }
    return "err keepalive: add|remove|clear|list";
}

// ------------------------------------------------------------------------------------------------
// Hyprland's interactive move/resize

static void pollDrag() {
    if (!g_layoutManager || g->conns.empty())
        return;
    auto const& dc   = g_layoutManager->dragController();
    auto        t    = dc ? dc->target() : nullptr;
    PHLWINDOW   w    = t ? t->window() : nullptr;
    int         mode = w ? sc<int>(dc->mode()) : -1;
    auto        last = g->dragWindow.lock();
    if (w == last && mode == g->dragMode)
        return;
    auto kind = [](int m) { return m == MBIND_MOVE ? "move" : "resize"; };
    if (g->dragMode >= 0)
        postEvent(std::format("dragend,{},{}", last ? addrOf(last) : std::string{"0x0"}, kind(g->dragMode)));
    if (w && mode >= 0)
        postEvent(std::format("dragstart,{},{}", addrOf(w), kind(mode)));
    g->dragWindow = w;
    g->dragMode   = w ? mode : -1;
}

// ------------------------------------------------------------------------------------------------
// capture: the mouse for xr-warp

static bool capturing() {
    if (!g || !g->capturer || g->passing)
        return false;
    // An app holds the pointer (locked or confined: a 3D view dragged, a game): it's Hyprland's,
    // relative motion and all, until the app lets go.
    if (g_pInputManager->isConstrained())
        return false;
    return std::chrono::duration_cast<std::chrono::milliseconds>(Time::steadyNow() - g->capturerHeard).count() < CAPTURE_DEAD_MS;
}

static void tellRaw(const char* data, size_t len) {
    if (!g->capturer)
        return;
    (void)!send(g->capturer->fd, data, len, MSG_DONTWAIT | MSG_NOSIGNAL); // dropped if it doesn't read
}

static void pingIdleActivity() {
    if (!PROTO::idle)
        return;
    const auto now = Time::steadyNow();
    if (now - g->lastIdlePing >= std::chrono::milliseconds(250)) {
        g->lastIdlePing = now;
        PROTO::idle->onActivity();
    }
}

typedef void (*origMouseMoved)(CInputManager*, IPointer::SMotionEvent);

static void hkMouseMoved(CInputManager* self, IPointer::SMotionEvent e) {
    if (capturing()) {
        pingIdleActivity();
        g->lastUnaccel = e.unaccel;
        g->lastDevice  = e.device;
        char buf[64];
        auto res = std::format_to_n(buf, sizeof(buf), "m {:.4f} {:.4f}\n", e.delta.x, e.delta.y);
        tellRaw(buf, sc<size_t>(res.out - buf));
        return;
    }
    ((origMouseMoved)g->moveHook->m_original)(self, e);
}

static bool hookMotion() {
    for (auto const& f : HyprlandAPI::findFunctionsByName(PHANDLE, "onMouseMoved")) {
        if (!f.demangled.contains("CInputManager::onMouseMoved"))
            continue;
        g->moveHook = HyprlandAPI::createFunctionHook(PHANDLE, f.address, (void*)&hkMouseMoved);
        if (g->moveHook && g->moveHook->hook())
            return true;
        if (g->moveHook)
            HyprlandAPI::removeFunctionHook(PHANDLE, g->moveHook);
        g->moveHook = nullptr;
    }
    return false;
}

static std::string opCapture(bool on) {
    if (on && !g->moveHook)
        return "err capture: couldn't hook Hyprland's pointer motion";
    if (on) {
        if (!g->current)
            return "err capture: only over the stream socket";
        g->capturer      = g->current;
        g->capturerHeard = Time::steadyNow();
        g->sentMods      = ~0u;
        g->idleMods      = true;
        scheduleIdle();
    } else if (g->capturer == g->current || !g->current)
        g->capturer = nullptr;
    return "";
}

// Input going to Hyprland on a screen again: the keyboard back to Hyprland's focus if a window in
// the space had it (else, Hyprland's focus unchanged, it would stay with that window).
static void keyboardHome() {
    if (g->kbWindow)
        opKeyboard(nullptr);
}

// Out of sight (the cursor in the space, off every screen): Hyprland's cursor put away without
// Hyprland's focus following it there (no monitor focus, no window), only hover left.
static std::string opPark(const Vector2D& p) {
    Pointer::mgr()->warpTo(p);
    g_pSeatManager->setPointerFocus(nullptr, {});
    return "";
}

// A jump (onto a screen): the cursor put there.
static std::string opWarp(const Vector2D& p) {
    keyboardHome();
    Pointer::mgr()->warpTo(p);
    g_pInputManager->simulateMouseMovement();
    g_pInputManager->onPointerFrame();
    return "";
}

// A move on a screen: through Hyprland's own motion path, as the mouse's would have gone (relative
// motion for apps that read it, constraints, Hyprland's drags, focus), ending a pointer frame.
static std::string opTo(const Vector2D& p) {
    keyboardHome();
    const auto  delta = p - Pointer::mgr()->position();
    SScopedFlag guard(g->passing);
    g_pInputManager->onMouseMoved(
        IPointer::SMotionEvent{.timeMs = nowMs(), .delta = delta, .unaccel = g->lastUnaccel, .mouse = true, .device = g->lastDevice.lock()});
    g_pInputManager->onPointerFrame();
    return "";
}

static std::string opClick(uint32_t button, bool pressed) {
    keyboardHome();
    SScopedFlag guard(g->passing);
    g_pInputManager->onMouseButton(
        IPointer::SButtonEvent{.timeMs = nowMs(), .button = button, .state = pressed ? WL_POINTER_BUTTON_STATE_PRESSED : WL_POINTER_BUTTON_STATE_RELEASED, .mouse = true},
        nullptr);
    g_pInputManager->onPointerFrame();
    return "";
}

static std::string opScroll(bool horizontal, double delta, int32_t v120, uint32_t source) {
    if (source > WL_POINTER_AXIS_SOURCE_WHEEL_TILT)
        source = WL_POINTER_AXIS_SOURCE_WHEEL;
    SScopedFlag guard(g->passing);
    g_pInputManager->onMouseWheel(
        IPointer::SAxisEvent{.timeMs        = nowMs(),
                             .source        = sc<wl_pointer_axis_source>(source),
                             .axis          = horizontal ? WL_POINTER_AXIS_HORIZONTAL_SCROLL : WL_POINTER_AXIS_VERTICAL_SCROLL,
                             .delta         = delta,
                             .deltaDiscrete = v120,
                             .mouse         = true},
        nullptr);
    g_pInputManager->onPointerFrame();
    return "";
}

// A mouse that isn't there (tests): into Hyprland as a real one would come, capture and all.
static std::string opFake(const std::string_view* a, size_t n) {
    if (n == 4 && a[1] == "move") {
        double dx = 0, dy = 0;
        if (!parseDouble(a[2], dx) || !parseDouble(a[3], dy))
            return "err fake: bad move coordinates";
        Vector2D d{dx, dy};
        g_pInputManager->onMouseMoved(IPointer::SMotionEvent{.timeMs = nowMs(), .delta = d, .unaccel = d, .mouse = true});
        g_pInputManager->onPointerFrame();
        return "";
    }
    if (n == 4 && a[1] == "button") {
        uint32_t code = 0;
        if (!parseU32(a[2], code))
            return "err fake: bad button code";
        g_pInputManager->onMouseButton(
            IPointer::SButtonEvent{.timeMs = nowMs(), .button = code, .state = a[3] == "1" ? WL_POINTER_BUTTON_STATE_PRESSED : WL_POINTER_BUTTON_STATE_RELEASED, .mouse = true},
            nullptr);
        g_pInputManager->onPointerFrame();
        return "";
    }
    if ((n == 5 || n == 6) && a[1] == "axis") {
        double   delta  = 0;
        int32_t  v120   = 0;
        uint32_t source = WL_POINTER_AXIS_SOURCE_WHEEL;
        if (!parseDouble(a[3], delta) || !parseI32(a[4], v120))
            return "err fake: bad axis values";
        if (n == 6 && (!parseU32(a[5], source) || source > WL_POINTER_AXIS_SOURCE_WHEEL_TILT))
            source = WL_POINTER_AXIS_SOURCE_WHEEL;
        g_pInputManager->onMouseWheel(
            IPointer::SAxisEvent{.timeMs        = nowMs(),
                                 .source        = sc<wl_pointer_axis_source>(source),
                                 .axis          = a[2] == "h" ? WL_POINTER_AXIS_HORIZONTAL_SCROLL : WL_POINTER_AXIS_VERTICAL_SCROLL,
                                 .delta         = delta,
                                 .deltaDiscrete = v120,
                                 .mouse         = true},
            nullptr);
        g_pInputManager->onPointerFrame();
        return "";
    }
    return "err fake: fake move <dx> <dy> | fake button <code> <1|0> | fake axis <v|h> <delta> <v120> [<source>]";
}

static void sendMods() {
    if (!capturing())
        return;
    auto m = g_pInputManager->getModsFromAllKBs();
    if (m != g->sentMods) {
        g->sentMods = m;
        char buf[32];
        auto res = std::format_to_n(buf, sizeof(buf), "k {}\n", m);
        tellRaw(buf, sc<size_t>(res.out - buf));
    }
}

// ------------------------------------------------------------------------------------------------
// deferred work (out of Hyprland's call stacks)

static int onIdle(void*) {
    g->idle = nullptr;
    try {
        if (g->idleGrab) {
            g->idleGrab = false;
            adoptPendingGrab();
        }
        if (g->idleFocusFix) {
            g->idleFocusFix = false;
            fixFocus();
        }
        if (g->idleDrag) {
            g->idleDrag = false;
            pollDrag();
        }
        if (g->idleMods) {
            g->idleMods = false;
            sendMods();
        }
    } catch (std::exception& e) { Log::logger->log(Log::ERR, "[xrwarp] idle: {}", e.what()); }
    return 0;
}

static void scheduleIdle() {
    if (!g->idle)
        g->idle = wl_event_loop_add_idle(g_pCompositor->m_wlEventLoop, [](void* d) { onIdle(d); }, nullptr);
}

// ------------------------------------------------------------------------------------------------
// commands (zero-allocation string_view tokenizer for the 1000 Hz hot path)

static size_t splitWords(std::string_view line, std::array<std::string_view, 8>& out) {
    size_t n = 0;
    size_t i = 0;
    while (i < line.size() && n < out.size()) {
        while (i < line.size() && (line[i] == ' ' || line[i] == '\t' || line[i] == '\r'))
            ++i;
        if (i >= line.size())
            break;
        size_t s = i;
        while (i < line.size() && line[i] != ' ' && line[i] != '\t' && line[i] != '\r')
            ++i;
        out[n++] = line.substr(s, i - s);
    }
    return n;
}

static std::string stateString() {
    auto        pw = g->ptr.window.lock();
    std::string keep;
    for (auto const& k : g->keep) {
        if (auto w = k.lock())
            keep += (keep.empty() ? "" : ",") + addrOf(w);
    }
    return std::format("pointer {} entered {} held {} | keyboard {} | keepalive {} | drag {} | capture {} | socket {}", pw ? addrOf(pw) : "-", g->ptr.surface ? "yes" : "no",
                       g->ptr.held.size(), g->kbWindow ? addrOf(g->kbWindow.lock()) : "-", keep.empty() ? "-" : keep,
                       g->dragMode >= 0 ? addrOf(g->dragWindow.lock()) : "-", capturing() ? "on" : g->capturer ? "silent" : "off", g->sockPath);
}

static std::string runOp(const std::string_view* a, size_t n) {
    if (n == 0)
        return "";
    const auto op = a[0];

    // Hot 1000 Hz ops checked first.
    if (op == "to") {
        double x = 0, y = 0;
        if (n != 3 || !parseDouble(a[1], x) || !parseDouble(a[2], y))
            return "err to: to <x> <y>";
        return opTo({x, y});
    }
    if (op == "pointer" || op == "motion") {
        double x = 0, y = 0;
        if (n != 4 || !parseDouble(a[2], x) || !parseDouble(a[3], y))
            return "err pointer: pointer <address> <x> <y>";
        auto w = windowFromAddr(a[1]);
        if (!w)
            return std::format("err pointer: no such window {}", a[1]);
        return opPointer(w, {x, y});
    }
    if (op == "warp") {
        double x = 0, y = 0;
        if (n != 3 || !parseDouble(a[1], x) || !parseDouble(a[2], y))
            return "err warp: warp <x> <y>";
        return opWarp({x, y});
    }
    if (op == "beat")
        return "";
    if (op == "park") {
        double x = 0, y = 0;
        if (n != 3 || !parseDouble(a[1], x) || !parseDouble(a[2], y))
            return "err park: park <x> <y>";
        return opPark({x, y});
    }
    if (op == "click") {
        uint32_t code = 0;
        if (n != 3 || !parseU32(a[1], code))
            return "err click: click <code> <1|0>";
        return opClick(code, a[2] == "1");
    }
    if (op == "button") {
        uint32_t code = 0;
        if (n != 3 || !parseU32(a[1], code))
            return "err button: button <code> <1|0>";
        return opButton(code, a[2] == "1" || a[2] == "press" || a[2] == "down");
    }
    if (op == "scroll") {
        double   delta  = 0;
        int32_t  v120   = 0;
        uint32_t source = 0;
        if (n < 4 || n > 5 || (a[1] != "v" && a[1] != "h") || !parseDouble(a[2], delta) || !parseI32(a[3], v120) || (n == 5 && !parseU32(a[4], source)))
            return "err scroll: scroll <v|h> <delta> <v120> [<source>]";
        return opScroll(a[1] == "h", delta, v120, source);
    }
    if (op == "axis") {
        double delta = 0;
        if (n < 3 || n > 4 || (a[1] != "v" && a[1] != "h") || !parseDouble(a[2], delta))
            return "err axis: axis <v|h> <value> [<value120>]";
        std::optional<int32_t> v120;
        if (n == 4) {
            int32_t v = 0;
            if (!parseI32(a[3], v))
                return "err axis: bad value120";
            v120 = v;
        }
        return opAxis(a[1] == "h", delta, v120);
    }
    if (op == "leave") {
        vpLeave();
        g->ptr.window.reset();
        return "";
    }
    if (op == "keyboard") {
        if (n != 2)
            return "err keyboard: keyboard <address>|none";
        if (a[1] == "none" || a[1] == "-")
            return opKeyboard(nullptr);
        auto w = windowFromAddr(a[1]);
        if (!w)
            return std::format("err keyboard: no such window {}", a[1]);
        return opKeyboard(w);
    }
    if (op == "fake")
        return opFake(a, n);

    if (op == "ping" || op == "version")
        return std::format("xrwarp {} protocol {} hyprland {} socket {}", XRWARP_VERSION, XRWARP_PROTOCOL, GIT_COMMIT_HASH, g->sockPath);
    if (op == "state")
        return stateString();
    if (op == "capture") {
        if (n != 2 || (a[1] != "on" && a[1] != "off"))
            return "err capture: capture on|off";
        return opCapture(a[1] == "on");
    }
    if (op == "keepalive") {
        if (n == 2 && a[1] == "list") {
            std::string out;
            for (auto const& k : g->keep) {
                if (auto w = k.lock())
                    out += (out.empty() ? "" : " ") + addrOf(w);
            }
            return out.empty() ? "-" : out;
        }
        if (n == 2 && a[1] == "clear") {
            auto old = g->keep;
            g->keep.clear();
            for (auto const& k : old) {
                if (auto w = k.lock())
                    restoreSuspended(w);
            }
            return "";
        }
        if (n != 3)
            return "err keepalive: keepalive add|remove <address> | clear | list";
        auto w = windowFromAddr(a[2]);
        if (!w)
            return std::format("err keepalive: no such window {}", a[2]);
        return opKeep(a[1], w);
    }

    return std::format("err unknown op {}", op);
}

// Several ops, separated by ';' or newlines. Replies of the ops that have one, one per line.
static std::string runScript(std::string_view script) {
    std::string                    out;
    std::array<std::string_view, 8> toks;
    size_t                         start = 0;
    while (start <= script.size()) {
        size_t end = script.find_first_of(";\n", start);
        if (end == std::string_view::npos)
            end = script.size();
        size_t            n = splitWords(script.substr(start, end - start), toks);
        const std::string_view* p = toks.data();
        if (n > 0 && p[0] == "xrwarp") {
            ++p;
            --n;
        }
        if (n > 0) {
            std::string r;
            try {
                r = runOp(p, n);
            } catch (std::exception& e) { r = std::format("err {}: bad argument ({})", p[0], e.what()); }
            if (!r.empty()) {
                out += r;
                out.push_back('\n');
            }
        }
        start = end + 1;
    }
    return out;
}

static std::string onHyprctl(eHyprCtlOutputFormat, std::string request) {
    auto out = runScript(request);
    if (out.empty())
        return "ok";
    if (out.ends_with('\n'))
        out.pop_back();
    return out;
}

// ------------------------------------------------------------------------------------------------
// stream socket

static bool connAlive(SConn* c) {
    return std::ranges::any_of(g->conns, [&](auto const& u) { return u.get() == c; });
}

static void closeConn(SConn* c) {
    if (!connAlive(c))
        return;
    if (g->capturer == c)
        g->capturer = nullptr;
    if (g->current == c)
        g->current = nullptr;
    if (c->src)
        wl_event_source_remove(c->src);
    if (c->fd >= 0)
        close(c->fd);
    std::erase_if(g->conns, [&](auto const& u) { return u.get() == c; });
}

static int onConn(int fd, uint32_t mask, void* data) {
    auto c = sc<SConn*>(data);
    try {
        if (mask & WL_EVENT_READABLE) {
            char buf[8192];
            while (true) {
                auto n = read(fd, buf, sizeof(buf));
                if (n > 0) {
                    if (g->capturer == c)
                        g->capturerHeard = Time::steadyNow();
                    c->in.append(buf, n);
                    if (c->in.size() > (1 << 20)) { // a runaway client
                        closeConn(c);
                        return 0;
                    }
                    continue;
                }
                if (n == 0) {
                    // peer closed: run what's complete from a local copy, then drop it safely
                    if (!c->in.empty()) {
                        std::string tail = std::move(c->in);
                        c->in.clear();
                        g->current = c;
                        runScript(tail);
                        if (g->current == c)
                            g->current = nullptr;
                    }
                    closeConn(c);
                    return 0;
                }
                if (errno == EINTR)
                    continue;
                break; // EAGAIN
            }
            auto nl = c->in.rfind('\n');
            if (nl != std::string::npos) {
                std::string script = c->in.substr(0, nl);
                c->in.erase(0, nl + 1);
                g->current = c;
                auto out   = runScript(script);
                if (g->current != c) // closed while it ran
                    return 0;
                g->current = nullptr;
                if (!out.empty())
                    (void)!send(fd, out.data(), out.size(), MSG_DONTWAIT | MSG_NOSIGNAL); // dropped if the client doesn't read
            }
        }
        if (mask & (WL_EVENT_HANGUP | WL_EVENT_ERROR)) {
            closeConn(c);
            return 0;
        }
    } catch (std::exception& e) {
        Log::logger->log(Log::ERR, "[xrwarp] socket: {}", e.what());
        closeConn(c);
    }
    return 0;
}

static int onAccept(int fd, uint32_t, void*) {
    int cfd = accept4(fd, nullptr, nullptr, SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (cfd < 0)
        return 0;
    if (g->conns.size() >= 16) {
        close(cfd);
        return 0;
    }
    auto c = makeUnique<SConn>();
    c->fd  = cfd;
    c->src = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, cfd, WL_EVENT_READABLE, onConn, c.get());
    if (!c->src) {
        close(cfd);
        return 0;
    }
    g->conns.emplace_back(std::move(c));
    return 0;
}

static void startSocket() {
    g->sockPath = g_pCompositor->m_instancePath + "/.xrwarp.sock";
    sockaddr_un addr{.sun_family = AF_UNIX};
    if (g->sockPath.size() >= sizeof(addr.sun_path)) {
        g->sockPath = "";
        return;
    }
    std::strncpy(addr.sun_path, g->sockPath.c_str(), sizeof(addr.sun_path) - 1);
    unlink(g->sockPath.c_str());
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0)
        return;
    if (bind(fd, rc<sockaddr*>(&addr), SUN_LEN(&addr)) < 0 || listen(fd, 8) < 0) {
        close(fd);
        g->sockPath = "";
        return;
    }
    g->listenFd  = fd;
    g->listenSrc = wl_event_loop_add_fd(g_pCompositor->m_wlEventLoop, fd, WL_EVENT_READABLE, onAccept, nullptr);
}

static void stopSocket() {
    while (!g->conns.empty())
        closeConn(g->conns.back().get());
    if (g->listenSrc)
        wl_event_source_remove(g->listenSrc);
    g->listenSrc = nullptr;
    if (g->listenFd >= 0)
        close(g->listenFd);
    g->listenFd = -1;
    if (!g->sockPath.empty())
        unlink(g->sockPath.c_str());
}

// ------------------------------------------------------------------------------------------------
// plugin entry points

APICALL EXPORT std::string PLUGIN_API_VERSION() {
    return HYPRLAND_API_VERSION;
}

APICALL EXPORT PLUGIN_DESCRIPTION_INFO PLUGIN_INIT(HANDLE handle) {
    PHANDLE = handle;

    const std::string HASH        = __hyprland_api_get_hash();
    const std::string CLIENT_HASH = __hyprland_api_get_client_hash();
    if (HASH != CLIENT_HASH) {
        HyprlandAPI::addNotification(PHANDLE, "[xrwarp] built for another Hyprland: rebuild it against this one's headers", CHyprColor{1.0, 0.2, 0.2, 1.0}, 8000);
        throw std::runtime_error("[xrwarp] version mismatch");
    }

    g = new SState();

    g->cmd = HyprlandAPI::registerHyprCtlCommand(PHANDLE, SHyprCtlCommand{.name = "xrwarp", .exact = false, .fn = onHyprctl});

    // Single mouse-button listener handling both capture and active-client event forwarding.
    g->lButton = Event::bus()->m_events.input.mouse.button.listen([](IPointer::SButtonEvent e, Event::SCallbackInfo& info) {
        if (capturing()) {
            pingIdleActivity();
            sendMods();
            char buf[32];
            auto res = std::format_to_n(buf, sizeof(buf), "b {} {}\n", e.button, e.state == WL_POINTER_BUTTON_STATE_PRESSED ? 1 : 0);
            tellRaw(buf, sc<size_t>(res.out - buf));
            info.cancelled = true;
            return;
        }
        if (g->conns.empty())
            return;
        const auto P = g_pInputManager->getMouseCoordsInternal();
        postEvent(std::format("button,{},{},{:.0f},{:.0f}", e.button, e.state == WL_POINTER_BUTTON_STATE_PRESSED ? 1 : 0, P.x, P.y));
        g->idleDrag = true; // Hyprland starts/ends its drags while handling this button
        scheduleIdle();
    });
    g->lMove = Event::bus()->m_events.input.mouse.move.listen([](Vector2D, Event::SCallbackInfo&) {
        if (!g->conns.empty())
            pollDrag();
    });
    g->lActive   = Event::bus()->m_events.window.active.listen([](PHLWINDOW w, Desktop::eFocusReason) { onWindowActive(w); });
    g->lPtrFocus = g_pSeatManager->m_events.pointerFocusChange.listen([] { onPointerFocusChange(); });
    g->lCapAxis  = Event::bus()->m_events.input.mouse.axis.listen([](IPointer::SAxisEvent e, Event::SCallbackInfo& info) {
        if (!capturing())
            return;
        pingIdleActivity();
        char buf[64];
        auto res = std::format_to_n(buf, sizeof(buf), "w {} {:.4f} {} {}\n", e.axis == WL_POINTER_AXIS_HORIZONTAL_SCROLL ? "h" : "v", e.delta, e.deltaDiscrete, sc<int>(e.source));
        tellRaw(buf, sc<size_t>(res.out - buf));
        info.cancelled = true;
    });
    g->lKey = Event::bus()->m_events.input.keyboard.key.listen([](IKeyboard::SKeyEvent, Event::SCallbackInfo&) {
        if (!capturing())
            return;
        g->idleMods = true;
        scheduleIdle();
    });
    if (!hookMotion())
        HyprlandAPI::addNotification(PHANDLE, "[xrwarp] couldn't hook Hyprland's pointer motion: xr-warp can't have the mouse", CHyprColor{1.0, 0.6, 0.2, 1.0}, 8000);
    g->realFocus = g_pSeatManager->m_state.pointerFocus;

    startSocket();

    return {"xrwarp", "Primitives for xr-warp: direct pointer/keyboard to windows, keep-alive, drag events", "xr-warp", XRWARP_VERSION};
}

APICALL EXPORT void PLUGIN_EXIT() {
    if (!g)
        return;
    try {
        vpLeave();
        if (g->kbWindow)
            opKeyboard(nullptr);
        auto keep = g->keep;
        g->keep.clear();
        for (auto const& k : keep) {
            if (auto w = k.lock())
                restoreSuspended(w);
        }
    } catch (...) {}

    g->lButton.reset();
    g->lMove.reset();
    g->lActive.reset();
    g->lPtrFocus.reset();
    g->lCapAxis.reset();
    g->lKey.reset();
    g->capturer = nullptr;
    g->lastDevice.reset();
    if (g->moveHook)
        HyprlandAPI::removeFunctionHook(PHANDLE, g->moveHook);
    g->moveHook = nullptr;
    if (g->cmd)
        HyprlandAPI::unregisterHyprCtlCommand(PHANDLE, g->cmd);
    g->cmd.reset();
    if (g->tickTimer)
        wl_event_source_remove(g->tickTimer);
    g->tickTimer = nullptr;
    if (g->idle)
        wl_event_source_remove(g->idle);
    g->idle = nullptr;
    stopSocket();
    delete g;
    g = nullptr;
}
