//! The desk: the space's items kept in step with Hyprland, the mouse in both of its ways, and what's
//! drawn. As xreal-spatial-desk's `app.c`:
//!
//!   use (always, but while arranging): the real cursor is on an item's output and works as it always
//!       does. At an item's edge it goes on to the next item that way, across the gap (`Space::cross`).
//!   arrange (Super+Alt+Q, again or Esc to go back): the cursor is ours and lives in the world (the
//!       real one locked and hidden, `arrange_input`). Drag an item to move it (it snaps side by side
//!       with a neighbour), drag a corner to resize it; right click for its resolution and scale, or
//!       to take it out; the wheel over an item resizes it, over empty space zooms the whole space.
//!       M adds a virtual monitor, W the window used last, A centres everything where you look,
//!       Del takes out what's under the cursor; double click goes back to use, there.
//!
//! A window's display stays when its app closes: empty, for the next app opened there. Windows from
//! the saved layout go back to their places when they open. Everything is saved to `layout.json`.

use crate::arrange_input::{self, Ev};
use crate::capture::{self, Shared};
use crate::displays::{self, Displays, Op, State};
use crate::hypr::{self, Brief, Client};
use crate::mouse::{self, MEv, Zone};
use crate::render::{Chrome, Item as DrawItem, Scene};
use crate::space::{self, Edge, Hit, Item, Kind, Rect, Space};
use crate::ui::{self, Row, Sprite};
use glam::DQuat;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A new window's display or virtual monitor (xreal-spatial-desk's default: 16:10 at 1.5×).
const NEW_PX: (u32, u32) = (1920, 1200);
const NEW_SCALE: f64 = 1.5;
/// Layout pixels between our outputs, so the cursor can't step from one to the next by itself.
const PARK_GAP: i32 = 1000;
const RADIUS: f64 = 0.35;
const DRAG_DEGREES: f64 = 0.4;
const WARP_GRACE: Duration = Duration::from_millis(300);
const MISSING: Duration = Duration::from_millis(1500);

type PlacedEntry = (Instant, (i32, i32, i32, i32));
type HandleBox = (Handle, (f64, f64), (f64, f64));
type ToolbarGeom = (f32, f32, Vec<(f32, f32)>);

/// What Hyprland has, refreshed on a thread and shared via `Arc` (zero per-frame cloning).
#[derive(Default)]
struct View {
    monitors: Arc<Vec<Brief>>,
    clients: Vec<Client>,
    at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// The real cursor on a screen.
    Use,
    /// The cursor out in the space between them (it went off an edge with nothing close beyond):
    /// handles show as it nears a screen; onto a screen's content and it's the real cursor again.
    Space,
}

/// A handle that shows by an item as the cursor nears it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    /// The bar under it: drag to move.
    Bar,
    Close,
    More,
    /// "+" beside it (-1 left, 1 right): a new monitor there.
    Add(i8),
}

/// How far (degrees) a crossing may jump between the point it leaves and the one it lands on (only
/// screens that touch: across any gap, the cursor goes through the space, never jumps it).
const CROSS_JUMP: f64 = 0.05;
/// How long the cursor has to be against a screen's top edge before it goes out into the space
/// (the bar is there; the other edges let it go at once).
const EXIT_DWELL_TOP: Duration = Duration::from_millis(300);
/// Where the space cursor starts beyond the edge it left by, and how far into a screen it must go
/// to be the real cursor again (degrees).
const EXIT_OUT: f64 = 0.02;
const ENTER_IN: f64 = 0.05;
/// How near an item (degrees beyond its edges) the cursor brings out its handles.
const NEAR: f64 = 3.0;
/// How near (degrees) a corner, outside its item, the cursor takes it to resize.
const CORNER_GRAB: f64 = 0.6;
/// A new display's picture kept back this long after its first frame (the output settling: its first
/// frames, the wallpaper and the bar coming in), then faded in over FADE_IN.
const SETTLE: Duration = Duration::from_millis(700);
const FADE_IN: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
enum Drag {
    None,
    /// Pressed on item `i` at the cursor; becomes a move once the cursor goes past `DRAG_DEGREES`.
    Pending { i: usize, at: (f64, f64) },
    Move { i: usize, off: (f64, f64) },
    /// Resizing from a corner: the opposite corner (yaw, pitch) stays put.
    Resize { i: usize, anchor: (f64, f64), corner: usize },
    /// Ctrl+drag: everything.
    All { last: (f64, f64) },
    /// Shift+drag on a window inside a screen: pulled out onto a display of its own where dropped.
    Pull { address: String, title: String },
}

/// What a toolbar button does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tool {
    AddMonitor,
    AddWindow,
    Pull,
    MoveAll,
    Centre,
    Level,
}

/// A window being dragged (in use, by Hyprland): where it was, and where it'll go if dropped now.
#[derive(Clone, Debug)]
struct Carry {
    address: String,
    title: String,
    /// Its position and the cursor's at the last look.
    win: (i32, i32),
    cursor: (f64, f64),
    /// Held against an outer edge: since when, and the place beyond it (yaw, pitch).
    out: Option<(Instant, (f64, f64))>,
}

/// How long a dragged window has to be held at an edge before a drop there sends it out.
const CARRY_DWELL: Duration = Duration::from_millis(250);

/// The toolbar's place below where you look (degrees), and how far you may look away before it follows.
const BAR_BELOW: f64 = 10.5;
const BAR_FOLLOW: (f64, f64) = (16.0, 8.0);

struct Menu {
    /// The item it's for (None: the space's own menu).
    item: Option<usize>,
    rows: Vec<Row>,
    actions: Vec<Action>,
    /// Its top-left on the sphere.
    at: (f64, f64),
}

#[derive(Clone, Debug, PartialEq)]
enum Action {
    None,
    Resolution(u32, u32),
    Scale,
    Size,
    BringHere,
    PullOut,
    Curve,
    TakeOut,
    AddVirtual,
    AddWindow,
    CentreHere,
}

/// A scripted arrange event (see `main::answer`).
pub fn script_event(w: &[&str]) -> Option<Vec<Ev>> {
    let num = |i: usize| w.get(i).and_then(|s| s.parse::<f64>().ok());
    Some(match *w.first()? {
        "move" => {
            // In steps, as a mouse sends it, so a drag passes everything between.
            let (dx, dy) = (num(1)?, num(2)?);
            let n = ((dx.abs().max(dy.abs())) / 20.0).ceil().max(1.0);
            (0..n as usize).map(|_| Ev::Motion(dx / n, dy / n)).collect()
        }
        "down" => vec![Ev::Button { button: crate::arrange_input::BUTTON_LEFT, pressed: true }],
        "up" => vec![Ev::Button { button: crate::arrange_input::BUTTON_LEFT, pressed: false }],
        "right" => vec![Ev::Button { button: crate::arrange_input::BUTTON_RIGHT, pressed: true }, Ev::Button { button: crate::arrange_input::BUTTON_RIGHT, pressed: false }],
        "wheel" => vec![Ev::Wheel(num(1)?)],
        // Modifiers held from now on (1 Shift, 4 Ctrl; 0 none).
        "mods" => vec![Ev::Mods(num(1)? as u32)],
        _ => return None,
    })
}

pub struct Desk {
    injected: Vec<Ev>,
    pub space: Space,
    view: Arc<Mutex<Arc<View>>>,
    last_view: Option<Arc<View>>,
    layout_dirty: bool,
    last_zones: Vec<Zone>,
    last_own: bool,
    last_park: Option<(String, i32, i32)>,
    displays: Displays,
    caps: HashMap<String, (Arc<Mutex<Shared>>, Arc<AtomicBool>)>,
    /// Each capture's output size when it started (a capture is started again when that changes).
    cap_size: HashMap<String, (i32, i32)>,
    glasses: String,
    layout_path: PathBuf,
    dirty: Option<Instant>,
    /// Where our outputs start in the layout (right of everything else).
    park_x: i32,
    parked: HashMap<String, (i32, i32)>,
    /// The cursor on a window in the space (Hyprland's parked: ours drawn).
    on_window: bool,
    /// Each display's first picture (its capture's first frame): shown after SETTLE, faded in.
    revealed: HashMap<String, Instant>,
    /// A source that never has a picture: the calm panel shown until one has.
    panel: Arc<Mutex<capture::Shared>>,
    next_id: u32,
    mode: Mode,
    // use
    desk_item: Option<usize>,
    prev: Option<(f64, f64)>,
    warp: Option<(usize, Instant)>,
    rescued_at: Instant,
    /// Resting against an edge of item `i`: which, where along it (layout points), and when it
    /// goes out into the space.
    exit: Option<(usize, Edge, f64, Instant)>,
    /// When the cursor last went out into the space.
    entered_at: Instant,
    /// The real cursor's place on its item (u, v), for the handles' preview at its foot.
    use_uv: Option<(usize, f64, f64)>,
    // arrange
    input: Option<arrange_input::Input>,
    /// The mouse, ours (`mouse`): while it's there the cursor always lives in the space, and the
    /// rest of this (`follow`, `arrange`) is only the way without it.
    mouse: Option<mouse::Mouse>,
    /// A left button pressed on a screen and held (Hyprland's): the windows' places at the press.
    fwd_left: Option<HashMap<String, (i32, i32)>>,
    resync_at: Instant,
    synced: bool,
    cursor: (f64, f64),
    mods: u32,
    /// A window being dragged in use mode, and the clients' places at the last look (to see drags).
    carry: Option<Carry>,
    seen: HashMap<String, (i32, i32, bool)>,
    seen_at: Option<Instant>,
    /// Tiled windows seen lifted (floating: being dragged), until they're tiled again.
    lifted: std::collections::HashSet<String>,
    /// Windows already moved off the glasses' output (each once).
    rescued: std::collections::HashSet<String>,
    stray_at: Instant,
    /// Toolbar modes: the next drag pulls a window out of a screen; drags move everything.
    pull_mode: bool,
    move_all: bool,
    /// The toolbar's centre.
    bar_at: (f64, f64),
    drag: Drag,
    snapped: Option<usize>,
    hover: Option<Hit>,
    menu: Option<Menu>,
    toast: Option<(String, Instant, (f64, f64))>,
    // windows
    missing: HashMap<String, Instant>,
    /// Windows placed in the space: when, and their size (layout points).
    placed: HashMap<String, PlacedEntry>,
    /// Cooldown for `Op::Windowed` per window address.
    windowed_at: HashMap<String, Instant>,
    gaze: (f64, f64),
}

fn layout_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state"));
    base.join("xr-warp/layout.json")
}

fn is_ours(name: &str) -> bool {
    name.starts_with(displays::WINDOW_PREFIX) || name.starts_with(displays::VIRTUAL_PREFIX) || name == displays::STAGE
}

/// An item's own name among the rest (windows share the stage): the selection's and the renderer's key.
fn uid(it: &Item) -> String {
    if it.kind == Kind::Window {
        format!("{}#{}", displays::STAGE, if it.address.is_empty() { &it.key } else { &it.address })
    } else {
        it.display.clone()
    }
}

impl Desk {
    /// The space: `monitors` (the twins in glasses mode, else the real monitors) at the places the
    /// saved layout gives them, else as they stand on the desk, the one ahead `width_deg` wide; the
    /// layout's virtual monitors and windows too (windows wait for their window).
    pub fn new(monitors: &[hypr::Monitor], center: Option<&str>, width_deg: f64, glasses: &str) -> anyhow::Result<Desk> {
        let shown: Vec<&hypr::Monitor> = monitors.iter().filter(|m| !m.disabled && !m.is_glasses() && m.name != glasses && !is_ours(&m.name)).collect();
        let twins = shown.iter().any(|m| crate::takeover::is_twin(&m.name));
        let shown: Vec<&hypr::Monitor> = shown.into_iter().filter(|m| !twins || crate::takeover::is_twin(&m.name)).collect();
        anyhow::ensure!(!shown.is_empty(), "no monitors to show (only the glasses are on)");
        let real = |m: &hypr::Monitor| m.name.strip_prefix(crate::takeover::TWIN_PREFIX).unwrap_or(&m.name).to_string();
        let mid = match center {
            Some(n) => *shown.iter().find(|m| real(m) == n || m.name == n).ok_or_else(|| anyhow::anyhow!("no monitor {n}"))?,
            None => *shown.iter().find(|m| m.focused).unwrap_or(&shown[0]),
        };
        // Where each was on the desk (twins keep their monitors' desk places in the takeover plan's
        // order; their own layout places are parked apart, so the real monitors' are used).
        let desk_rect = |m: &hypr::Monitor| {
            let r = monitors.iter().find(|x| x.name == real(m)).unwrap_or(m);
            let (w, h) = r.logical_size();
            (r.x as f64, r.y as f64, w, h)
        };
        let (mx, my, mw, mh) = desk_rect(mid);
        let (cx, cy) = (mx + mw / 2.0, my + mh / 2.0);
        let k = width_deg / mw;
        let mut space = Space { items: vec![], k };
        for m in &shown {
            let (x, y, w, h) = desk_rect(m);
            let mut it = Item::new(Kind::Monitor, &real(m), &m.name, (m.width, m.height), m.scale);
            if m.transform % 2 == 1 {
                it.px = (m.height, m.width);
            }
            it.yaw = (x + w / 2.0 - cx) * k;
            it.pitch = -(y + h / 2.0 - cy) * k;
            it.width = w * k;
            space.items.push(it);
        }
        // The saved layout.
        let path = layout_path();
        let mut next_id = 1;
        if let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            for saved in Space::from_json(&v) {
                match saved.kind {
                    Kind::Monitor => {
                        if let Some(it) = space.items.iter_mut().find(|i| i.kind == Kind::Monitor && i.key == saved.key) {
                            it.yaw = saved.yaw;
                            it.pitch = saved.pitch;
                            it.width = saved.width;
                            it.curved = saved.curved;
                        }
                    }
                    Kind::Virtual => {
                        let mut it = saved;
                        it.dormant = true; // opened by `start`
                        space.items.push(it);
                    }
                    Kind::Window => space.items.push(saved),
                }
            }
            eprintln!("[desk] layout from {}", path.display());
        }
        for it in &space.items {
            if let Some(n) = it.key.strip_prefix("virtual-").and_then(|n| n.parse::<u32>().ok()) {
                next_id = next_id.max(n + 1);
            }
        }
        let park_x = monitors.iter().filter(|m| !m.disabled && !is_ours(&m.name)).map(|m| m.x + m.logical_size().0.ceil() as i32).max().unwrap_or(0) + 2000;
        let view: Arc<Mutex<Arc<View>>> = Arc::new(Mutex::new(Arc::new(View::default())));
        Ok(Desk {
            injected: vec![],
            space,
            view,
            last_view: None,
            layout_dirty: true,
            last_zones: vec![],
            last_own: false,
            last_park: None,
            displays: Displays::start(),
            caps: HashMap::new(),
            cap_size: HashMap::new(),
            glasses: glasses.to_string(),
            layout_path: path,
            dirty: None,
            park_x,
            parked: HashMap::new(),
            on_window: false,
            revealed: HashMap::new(),
            panel: Arc::new(Mutex::new(capture::Shared::default())),
            next_id,
            mode: Mode::Use,
            desk_item: None,
            prev: None,
            warp: None,
            rescued_at: Instant::now(),
            exit: None,
            entered_at: Instant::now(),
            use_uv: None,
            input: None,
            mouse: None,
            fwd_left: None,
            resync_at: Instant::now(),
            synced: false,
            cursor: (0.0, 0.0),
            mods: 0,
            carry: None,
            seen: HashMap::new(),
            seen_at: None,
            lifted: Default::default(),
            rescued: Default::default(),
            stray_at: Instant::now(),
            pull_mode: false,
            move_all: false,
            bar_at: (0.0, 0.0),
            drag: Drag::None,
            snapped: None,
            hover: None,
            menu: None,
            toast: None,
            missing: HashMap::new(),
            placed: HashMap::new(),
            windowed_at: HashMap::new(),
            gaze: (0.0, 0.0),
        })
    }

    /// Starts following Hyprland (until `running` goes false) and opens the layout's virtual monitors.
    pub fn start(&mut self, running: Arc<AtomicBool>) {
        // Prefer the plugin mouse (one cursor through the space); only start the Wayland fallback
        // overlay when the plugin isn't available.
        let sim = std::env::var_os("XR_WARP_SIM_MOUSE").is_some();
        match if sim { mouse::start_sim() } else { mouse::start() } {
            Ok(m) => {
                eprintln!("[desk] the mouse is ours: one cursor through the space");
                self.mouse = Some(m);
            }
            Err(e) => {
                eprintln!("[desk] the mouse stays Hyprland's ({e:#}); the cursor goes out at the edges instead");
                match arrange_input::start(&self.glasses) {
                    Ok(i) => self.input = Some(i),
                    Err(e) => eprintln!("[desk] no input surface for the space yet: {e:#}"),
                }
            }
        }
        let view = self.view.clone();
        std::thread::Builder::new()
            .name("xr.desk-view".into())
            .spawn(move || {
                while running.load(Ordering::Relaxed) {
                    if let Ok(m) = hypr::brief_monitors() {
                        if let Ok(c) = hypr::clients_with_monitors(&m) {
                            *view.lock().unwrap() = Arc::new(View { monitors: Arc::new(m), clients: c, at: Some(Instant::now()) });
                        }
                    }
                    std::thread::sleep(Duration::from_millis(90));
                }
            })
            .expect("spawning the desk view thread");
        let virtuals: Vec<usize> = self.space.items.iter().enumerate().filter(|(_, i)| i.kind == Kind::Virtual && i.dormant).map(|(n, _)| n).collect();
        for i in virtuals {
            self.space.items[i].dormant = false;
            let name = self.new_name(Kind::Virtual);
            self.open(i, name, None);
        }
    }

    fn new_name(&mut self, kind: Kind) -> String {
        let n = self.next_id;
        self.next_id += 1;
        format!("{}{n}", if kind == Kind::Window { displays::WINDOW_PREFIX } else { displays::VIRTUAL_PREFIX })
    }

    /// Item `i` gets output `name` (made now), with `window` filling it.
    fn open(&mut self, i: usize, name: String, window: Option<String>) {
        let at = self.park_slot(&name, self.space.items[i].points());
        let it = &mut self.space.items[i];
        it.display = name.clone();
        if it.kind == Kind::Virtual && it.key.is_empty() {
            it.key = format!("virtual-{}", name.trim_start_matches(displays::VIRTUAL_PREFIX));
        }
        self.displays.send(Op::Open { name, px: it.px, scale: it.scale, at, bare: it.kind == Kind::Window, window });
        self.touch();
    }

    /// A place in the layout for one of our outputs: right of the others, with a gap.
    fn park_slot(&mut self, name: &str, points: (f64, f64)) -> (i32, i32) {
        if let Some(p) = self.parked.get(name) {
            return *p;
        }
        let x = self.parked.iter().map(|(n, (x, _))| x + self.space.items.iter().find(|i| &i.display == n).map(|i| i.points().0.ceil() as i32).unwrap_or(4000)).max().map(|r| r + PARK_GAP).unwrap_or(self.park_x);
        let _ = points;
        self.parked.insert(name.to_string(), (x, 0));
        (x, 0)
    }

    /// Our outputs placed again in a row (after one changed size).
    fn repark(&mut self) {
        let mut x = self.park_x;
        let ours: Vec<usize> = self.space.items.iter().enumerate().filter(|(_, i)| i.kind == Kind::Virtual && is_ours(&i.display)).map(|(n, _)| n).collect();
        for i in ours {
            let it = &self.space.items[i];
            let at = (x, 0);
            if self.parked.get(&it.display) != Some(&at) {
                self.parked.insert(it.display.clone(), at);
                self.displays.send(Op::Update { name: it.display.clone(), px: it.px, scale: it.scale, at });
            }
            x += it.points().0.ceil() as i32 + PARK_GAP;
        }
    }

    fn touch(&mut self) {
        self.dirty = Some(Instant::now());
        self.layout_dirty = true;
    }

    fn save(&mut self) {
        let v = self.space.to_json();
        if let Some(d) = self.layout_path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = self.layout_path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&v).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.layout_path);
        }
        self.dirty = None;
    }

    fn say(&mut self, text: impl Into<String>) {
        let t = text.into();
        eprintln!("[desk] {t}");
        self.toast = Some((t, Instant::now(), self.gaze));
    }

    /// Once a frame.
    pub fn tick(&mut self, head: DQuat) {
        self.gaze = crate::gaze(head);
        let view = self.view.lock().unwrap().clone();
        if view.at.is_none() {
            return;
        }
        // Only run Hyprland view reconciliation when `xr.desk-view` delivered a fresh snapshot (~11 Hz).
        let new_view = self.last_view.as_ref().is_none_or(|v| !Arc::ptr_eq(v, &view));
        if new_view {
            self.last_view = Some(view.clone());
            for it in &mut self.space.items {
                let next_rect = if it.kind == Kind::Window {
                    view.clients.iter().find(|c| !it.address.is_empty() && c.address == it.address).map(|c| Rect { x: c.x, y: c.y, w: c.w, h: c.h })
                } else {
                    view.monitors.iter().find(|m| m.name == it.display).map(|m| Rect { x: m.x, y: m.y, w: m.w, h: m.h })
                };
                if let Some(r) = next_rect {
                    if it.rect != r {
                        it.rect = r;
                        self.layout_dirty = true;
                    }
                }
            }
            self.windows(&view);
            self.captures(&view);
            self.layout_dirty = true;
        }
        // Pictures arriving; displays gone forgotten (a capture only restarted keeps its picture).
        for (n, (sh, _)) in &self.caps {
            if !self.revealed.contains_key(n) && sh.lock().unwrap().frames > 0 {
                self.revealed.insert(n.clone(), Instant::now());
            }
        }
        let items = &self.space.items;
        self.revealed.retain(|n, _| items.iter().any(|i| &i.display == n));
        match (self.mouse.is_some(), self.mode) {
            (true, _) => self.pointer(&view),
            (false, Mode::Use) => self.follow(&view),
            (false, Mode::Space) => self.arrange(),
        }
        if self.dirty.is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            self.save();
        }
        if self.toast.as_ref().is_some_and(|t| t.1.elapsed() > Duration::from_secs(3)) {
            self.toast = None;
        }
    }

    /// A capture for every shown output, none for the rest.
    fn captures(&mut self, view: &View) {
        let want: Vec<String> = self
            .space
            .items
            .iter()
            .filter(|i| {
                i.live()
                    && if i.kind == Kind::Window {
                        i.display.starts_with("window:") && view.clients.iter().any(|c| c.address == i.address && c.workspace_name == displays::SPACE_WS)
                    } else {
                        (!is_ours(&i.display) || matches!(self.displays.state(&i.display), Some(State::Open { .. }))) && view.monitors.iter().any(|m| m.name == i.display)
                    }
            })
            .map(|i| i.display.clone())
            .collect();
        for n in &want {
            // (A window's capture follows its size itself.)
            let size = view.monitors.iter().find(|m| &m.name == n).map(|m| (m.w, m.h)).unwrap_or_default();
            if !n.starts_with("window:") && self.cap_size.get(n).is_some_and(|s| *s != size) {
                if let Some((_, alive)) = self.caps.remove(n) {
                    alive.store(false, Ordering::Relaxed);
                }
            }
            self.cap_size.insert(n.clone(), size);
            if !self.caps.contains_key(n) {
                let alive = Arc::new(AtomicBool::new(true));
                self.caps.insert(n.clone(), (capture::start(n.clone(), alive.clone()), alive));
            }
        }
        self.caps.retain(|n, (_, alive)| {
            let keep = want.contains(n);
            if !keep {
                alive.store(false, Ordering::Relaxed);
            }
            keep
        });
    }

    /// Windows on their displays: kept fullscreen, a closed one leaves its display empty, an app
    /// opened on an empty display fills it, a window from the layout goes to its place when it opens.
    fn windows(&mut self, view: &View) {
        // A window that opened on the glasses' own output (it's a monitor too, and gets focus while
        // arranging) is out of sight there: onto the screen you're looking at.
        let carried = self.carry.as_ref().map(|k| k.address.clone()).unwrap_or_default();
        let stray: Vec<&Client> = view.clients.iter().filter(|c| c.monitor == self.glasses && c.workspace > 0 && c.address != carried).collect();
        if !stray.is_empty() && self.stray_at.elapsed() > Duration::from_millis(700) {
            self.stray_at = Instant::now();
            // The screen nearest where you look (a monitor, not a window on the stage).
            let near = self
                .space
                .items
                .iter()
                .filter(|i| i.live() && i.kind != Kind::Window)
                .min_by(|a, b| {
                    let d = |i: &Item| space::wrap(i.yaw - self.gaze.0).powi(2) + (i.pitch - self.gaze.1).powi(2);
                    d(a).total_cmp(&d(b))
                })
                .map(|i| i.display.clone());
            let to = near.and_then(|d| view.monitors.iter().find(|m| m.name == d).map(|m| m.workspace)).filter(|w| *w > 0).unwrap_or_else(|| self.fallback_ws());
            for c in stray {
                if self.rescued.insert(c.address.clone()) {
                    eprintln!("[desk] {} opened on the glasses' output; to workspace {to}", c.class);
                }
                self.displays.send(Op::MoveWindow { address: c.address.clone(), ws: to });
            }
        }
        let in_use: Vec<String> = self.space.items.iter().filter(|i| !i.address.is_empty()).map(|i| i.address.clone()).collect();
        let mut gone = vec![];
        for idx in 0..self.space.items.len() {
            let it = &self.space.items[idx];
            if it.kind != Kind::Window {
                continue;
            }
            if it.dormant {
                // Its window, if it's opened (the same title first, else the same app).
                let free = |c: &&Client| !in_use.contains(&c.address) && !is_ours(&c.monitor) && c.monitor != self.glasses && !c.class.is_empty();
                let found = view.clients.iter().filter(free).find(|c| c.class == it.key && c.title == it.title).or_else(|| view.clients.iter().filter(free).find(|c| c.class == it.key)).cloned();
                if let Some(c) = found {
                    let it = &mut self.space.items[idx];
                    it.dormant = false;
                    it.address = c.address.clone();
                    it.title = c.title.clone();
                    it.home_ws = if c.monitor == self.glasses || is_ours(&c.monitor) || c.workspace <= 0 { 0 } else { c.workspace };
                    eprintln!("[desk] {} back to its place", c.class);
                    self.place_in_space(idx);
                }
                continue;
            }
            let address = it.address.clone();
            match view.clients.iter().find(|c| c.address == address) {
                Some(c) => {
                    self.missing.remove(&address);
                    // Just sent there (the stage may still be being made): not yet.
                    let placing = self.placed.get(&address).is_some_and(|p| p.0.elapsed() < Duration::from_secs(5));
                    if c.workspace_name != displays::SPACE_WS && !placing {
                        // Moved out of the space (a key sent it to a workspace): it's back on the monitors.
                        eprintln!("[desk] {} left the space", c.class);
                        gone.push((idx, false));
                        continue;
                    }
                    if c.title != it.title {
                        self.space.items[idx].title = c.title.clone();
                    }
                    if c.fullscreen != 0 && c.workspace_name == displays::SPACE_WS {
                        // A video gone fullscreen: it fills its window instead (throttled per window).
                        let due = self.windowed_at.get(&address).is_none_or(|t| t.elapsed() > Duration::from_millis(500));
                        if due {
                            self.windowed_at.insert(address.clone(), Instant::now());
                            self.displays.send(Op::Windowed { address: address.clone() });
                        }
                    }
                }
                None => {
                    // Closed: its place is kept, for when the app opens again.
                    let since = *self.missing.entry(address.clone()).or_insert_with(Instant::now);
                    if since.elapsed() > MISSING {
                        self.missing.remove(&address);
                        gone.push((idx, true));
                    }
                }
            }
        }
        for (idx, keep) in gone.into_iter().rev() {
            if keep {
                let it = &mut self.space.items[idx];
                it.dormant = true;
                it.address.clear();
                it.display.clear();
                eprintln!("[desk] {} closed; its place is kept", it.key);
            } else {
                self.forget(idx);
            }
            self.touch();
        }
    }

    /// Item `i` (a window) into the space: onto its hidden workspace at its size, kept drawing
    /// (the plugin), captured on its own.
    fn place_in_space(&mut self, i: usize) {
        let address = self.space.items[i].address.clone();
        self.space.items[i].display = format!("window:{address}");
        let (w, h) = self.space.items[i].points();
        let rect = (0, 0, w.round() as i32, h.round() as i32);
        self.displays.send(Op::Place { address: address.clone(), rect, adopt: true });
        self.placed.insert(address, (Instant::now(), rect));
        self.touch();
    }

    /// Fixes up all item indices after `self.space.items.remove(i)`.
    fn on_item_removed(&mut self, i: usize) {
        let remap = |idx: usize| -> Option<usize> {
            if idx == i {
                None
            } else if idx > i {
                Some(idx - 1)
            } else {
                Some(idx)
            }
        };
        self.desk_item = self.desk_item.and_then(remap);
        self.snapped = self.snapped.and_then(remap);
        self.use_uv = self.use_uv.and_then(|(d, u, v)| remap(d).map(|nd| (nd, u, v)));
        self.exit = self.exit.and_then(|(d, e, a, t)| remap(d).map(|nd| (nd, e, a, t)));
        self.warp = None;
        self.hover = None;
        self.drag = match std::mem::replace(&mut self.drag, Drag::None) {
            Drag::Pending { i: d, at } => remap(d).map_or(Drag::None, |nd| Drag::Pending { i: nd, at }),
            Drag::Move { i: d, off } => remap(d).map_or(Drag::None, |nd| Drag::Move { i: nd, off }),
            Drag::Resize { i: d, anchor, corner } => remap(d).map_or(Drag::None, |nd| Drag::Resize { i: nd, anchor, corner }),
            other => other,
        };
        if let Some(m) = &mut self.menu {
            if let Some(mi) = m.item {
                match remap(mi) {
                    Some(nmi) => m.item = Some(nmi),
                    None => self.menu = None,
                }
            }
        }
        self.layout_dirty = true;
    }

    /// Item `i` out of the space, its window left where it is.
    fn forget(&mut self, i: usize) {
        let it = self.space.items.remove(i);
        self.placed.remove(&it.address);
        self.windowed_at.remove(&it.address);
        self.on_item_removed(i);
    }

    // ---- use: the real cursor, across gaps ----

    fn follow(&mut self, view: &View) {
        let Ok((x, y)) = hypr::cursor() else { return };
        if self.carrying(view, (x, y)) {
            return;
        }
        if let Some((i, at)) = self.warp {
            let there = self.space.items.get(i).is_some_and(|t| t.rect.contains(x, y));
            if there || at.elapsed() > WARP_GRACE {
                self.warp = None;
            } else {
                return;
            }
        }
        let inside = self.space.items.iter().position(|it| it.live() && it.rect.w > 0 && it.rect.contains(x, y));
        if let Some(i) = inside {
            if self.desk_item != Some(i) {
                self.desk_item = Some(i);
                self.prev = None;
            }
            let r = self.space.items[i].rect;
            let (u, v) = ((x - r.x as f64 + 0.5) / r.w as f64, (y - r.y as f64 + 0.5) / r.h as f64);
            self.use_uv = Some((i, u, v));
            let (l, rr, t, b) = (r.x as f64, (r.right() - 1) as f64, r.y as f64, (r.bottom() - 1) as f64);
            // Against an edge (Hyprland stops the cursor at the layout's outer edges).
            let pinned = if x <= l {
                Some(Edge::Left)
            } else if x >= rr {
                Some(Edge::Right)
            } else if y <= t {
                Some(Edge::Top)
            } else if y >= b {
                Some(Edge::Bottom)
            } else {
                None
            };
            let arrived = self.prev.is_some_and(|(px, py)| match pinned {
                Some(Edge::Left) => px > l,
                Some(Edge::Right) => px < rr,
                Some(Edge::Top) => py > t,
                Some(Edge::Bottom) => py < b,
                None => false,
            });
            self.prev = Some((x, y));
            let Some(e) = pinned else {
                self.exit = None;
                return;
            };
            let (along, along_pt) = if matches!(e, Edge::Left | Edge::Right) { (v, y) } else { (u, x) };
            if arrived {
                if let Some((to, tu, tv)) = self.close_cross(i, e, along) {
                    self.send_cursor(to, tu, tv);
                    return;
                }
            }
            // Out into the space: at once off a side or the bottom; off the top after a moment (the
            // bar is there), sliding along it or not.
            let wait = if e == Edge::Top && self.space.items[i].kind != Kind::Window { EXIT_DWELL_TOP } else { Duration::ZERO };
            let due = match self.exit {
                Some((xi, xe, _, when)) if xi == i && xe == e => when,
                _ => {
                    let when = Instant::now() + wait;
                    self.exit = Some((i, e, along_pt, when));
                    when
                }
            };
            if Instant::now() >= due && self.dragging_window(x, y) {
                // A window held there: it's carried out (see `carrying`), the cursor stays.
                return;
            }
            if Instant::now() >= due {
                self.exit = None;
                let at = self.exit_point(i, e, u, v);
                eprintln!("[desk] off {} ({e:?}) into the space", self.space.items[i].name());
                self.enter_space(at);
            }
            return;
        }
        self.use_uv = None;
        // On the glasses' own output (the layout has it beside a monitor): out into the space, where
        // you look.
        let trapped = view.monitors.iter().any(|m| m.name == self.glasses && Rect { x: m.x, y: m.y, w: m.w, h: m.h }.contains(x, y));
        if trapped && self.rescued_at.elapsed() > Duration::from_millis(300) {
            self.rescued_at = Instant::now();
            // Off the screen it was on, where it left (the layout has the glasses beside it).
            let from = self.desk_item.zip(self.prev).and_then(|(i, (px, py))| {
                let it = self.space.items.get(i)?;
                let r = it.rect;
                let edge = if x >= r.right() as f64 {
                    Edge::Right
                } else if x < r.x as f64 {
                    Edge::Left
                } else if y < r.y as f64 {
                    Edge::Top
                } else {
                    Edge::Bottom
                };
                let (u, v) = ((px - r.x as f64) / r.w.max(1) as f64, (py - r.y as f64) / r.h.max(1) as f64);
                Some(self.exit_point(i, edge, u, v))
            });
            eprintln!("[desk] onto the glasses' output: into the space");
            self.enter_space(from.unwrap_or(self.gaze));
        }
        self.desk_item = None;
        self.prev = None;
        self.exit = None;
    }

    /// A window being dragged under the cursor at (x, y): the active one, floating (Hyprland lifts
    /// a dragged tiled window), the cursor on it. Asked fresh: the view can be 90 ms old.
    fn dragging_window(&self, x: f64, y: f64) -> bool {
        let Ok(clients) = hypr::clients() else { return false };
        clients.iter().any(|c| c.focus_history == 0 && c.floating && c.workspace > 0 && x >= c.x as f64 - 2.0 && x < (c.x + c.w) as f64 + 2.0 && y >= c.y as f64 - 2.0 && y < (c.y + c.h) as f64 + 2.0)
    }

    /// The crossing off item `i` through `edge`, if what it lands on is close by (else the cursor
    /// goes out into the space).
    fn close_cross(&self, i: usize, edge: Edge, along: f64) -> Option<(usize, f64, f64)> {
        let (to, tu, tv) = self.space.cross(i, edge, along)?;
        let from = &self.space.items[i];
        let (u, v) = match edge {
            Edge::Left => (0.0, along),
            Edge::Right => (1.0, along),
            Edge::Top => (along, 0.0),
            Edge::Bottom => (along, 1.0),
        };
        let (y0, p0) = from.at(u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        let (y1, p1) = self.space.items[to].at(tu, tv);
        ((space::wrap(y1 - y0).powi(2) + (p1 - p0).powi(2)).sqrt() <= CROSS_JUMP).then_some((to, tu, tv))
    }

    /// Just beyond item `i`'s `edge` at (u, v): where the space cursor starts.
    fn exit_point(&self, i: usize, edge: Edge, u: f64, v: f64) -> (f64, f64) {
        let (y, p) = self.space.items[i].at(u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        match edge {
            Edge::Left => (space::wrap(y - EXIT_OUT), p),
            Edge::Right => (space::wrap(y + EXIT_OUT), p),
            Edge::Top => (y, p + EXIT_OUT),
            Edge::Bottom => (y, p - EXIT_OUT),
        }
    }

    /// Drags of windows out into the space: a window dragged (Hyprland shows it floating, following the
    /// cursor) and held against an edge of a screen with nothing beyond goes out onto a display of its
    /// own, beyond that edge, when it's dropped there. True while a drag is on (no crossing then: it
    /// would carry the cursor away from the window).
    fn carrying(&mut self, view: &View, cursor: (f64, f64)) -> bool {
        // Only on a new look at the clients.
        if self.seen_at == view.at {
            return self.carry.is_some();
        }
        self.seen_at = view.at;
        let before = std::mem::replace(&mut self.seen, view.clients.iter().map(|c| (c.address.clone(), (c.x, c.y, c.floating))).collect());
        self.lifted.retain(|a| view.clients.iter().any(|c| &c.address == a && c.floating));
        let active = view.clients.iter().find(|c| c.focus_history == 0 && !is_ours(&c.monitor) && c.monitor != self.glasses && c.workspace > 0);
        if let Some(mut k) = self.carry.take() {
            let c = view.clients.iter().find(|c| c.address == k.address);
            let moved_with = c.is_some_and(|c| {
                let (dx, dy) = ((c.x - k.win.0) as f64, (c.y - k.win.1) as f64);
                let (cx, cy) = (cursor.0 - k.cursor.0, cursor.1 - k.cursor.1);
                c.floating && ((dx - cx).abs() < 3.0 && (dy - cy).abs() < 3.0)
            });
            let still = c.is_some_and(|c| c.floating) && (cursor.0 - k.cursor.0).abs() < 1.0 && (cursor.1 - k.cursor.1).abs() < 1.0;
            if moved_with || still {
                // Still held.
                let c = c.unwrap();
                k.win = (c.x, c.y);
                k.cursor = cursor;
                k.out = match (self.beyond_edge(view, cursor), k.out) {
                    (Some(p), Some((t, _))) => Some((t, p)),
                    (Some(p), None) => Some((Instant::now(), p)),
                    (None, _) => None,
                };
                self.carry = Some(k);
                return true;
            }
            // Dropped.
            if let Some((since, at)) = k.out {
                if since.elapsed() >= CARRY_DWELL {
                    eprintln!("[desk] {} dropped beyond the edge", k.title);
                    self.pull_out(&k.address, at);
                }
            }
            return false;
        }
        // A drag starting: the active window floating, following the cursor (a tiled one turns
        // floating while it's dragged).
        if let Some(c) = active {
            if let Some(&(bx, by, bf)) = before.get(&c.address) {
                let inside = cursor.0 >= c.x as f64 && cursor.0 < (c.x + c.w) as f64 && cursor.1 >= c.y as f64 && cursor.1 < (c.y + c.h) as f64;
                if !bf && c.floating {
                    self.lifted.insert(c.address.clone());
                }
                let lifted = self.lifted.contains(&c.address);
                let at_edge = lifted && self.beyond_edge(view, cursor).is_some();
                if c.floating && inside && (!bf || (bx, by) != (c.x, c.y) || at_edge) && (c.w, c.h) != (0, 0) {
                    eprintln!("[desk] carrying {}", if c.class.is_empty() { &c.title } else { &c.class });
                    let title = if c.class.is_empty() { c.title.clone() } else { c.class.clone() };
                    self.carry = Some(Carry { address: c.address.clone(), title, win: (c.x, c.y), cursor, out: None });
                    return true;
                }
            }
        }
        false
    }

    /// The cursor at an outer edge of a screen (nothing beyond in Hyprland's layout but the glasses'
    /// own output): where a window dropped there goes (its centre, beyond the edge).
    fn beyond_edge(&self, view: &View, (x, y): (f64, f64)) -> Option<(f64, f64)> {
        let i = self.space.items.iter().position(|it| it.live() && it.rect.w > 0 && it.kind != Kind::Window && it.rect.contains(x, y))?;
        let it = &self.space.items[i];
        let r = it.rect;
        let (l, rr, t, b) = (r.x as f64, (r.right() - 1) as f64, r.y as f64, (r.bottom() - 1) as f64);
        let (edge, step) = if x <= l + 1.0 {
            (Edge::Left, (-3.0, 0.0))
        } else if x >= rr - 1.0 {
            (Edge::Right, (3.0, 0.0))
        } else if y <= t + 1.0 {
            (Edge::Top, (0.0, -3.0))
        } else if y >= b - 1.0 {
            (Edge::Bottom, (0.0, 3.0))
        } else {
            return None;
        };
        let (nx, ny) = (x + step.0, y + step.1);
        let open = !view.monitors.iter().any(|m| m.name != self.glasses && Rect { x: m.x, y: m.y, w: m.w, h: m.h }.contains(nx, ny));
        if !open {
            return None;
        }
        let (u, v) = ((x - r.x as f64) / r.w as f64, (y - r.y as f64) / r.h as f64);
        let (ey, ep) = it.at(u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        let ghost = self.ghost(ey, ep);
        let (hw, hh) = (ghost.width / 2.0 + space::SNAP_GAP, ghost.height() / 2.0 + space::SNAP_GAP);
        Some(match edge {
            Edge::Left => (space::wrap(ey - hw), ep),
            Edge::Right => (space::wrap(ey + hw), ep),
            Edge::Top => (ey, ep + hh),
            Edge::Bottom => (ey, ep - hh),
        })
    }

    /// A new window display's shape, centred at (yaw, pitch).
    fn ghost(&self, yaw: f64, pitch: f64) -> Item {
        let mut g = Item::new(Kind::Window, "", "", NEW_PX, NEW_SCALE);
        g.width = (NEW_PX.0 as f64 / NEW_SCALE * self.space.k).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
        (g.yaw, g.pitch) = (yaw, pitch);
        g
    }

    fn nearest(&self, (yaw, pitch): (f64, f64)) -> Option<usize> {
        self.space
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| i.live() && i.rect.w > 0)
            .min_by(|a, b| {
                let d = |i: &Item| space::wrap(i.yaw - yaw).powi(2) + (i.pitch - pitch).powi(2);
                d(a.1).total_cmp(&d(b.1))
            })
            .map(|(n, _)| n)
    }

    /// The real cursor onto item `i` at (u, v); its window (or monitor) focused, so keys and new
    /// windows go there.
    fn send_cursor(&mut self, i: usize, u: f64, v: f64) {
        let it = &self.space.items[i];
        let r = it.rect;
        if r.w < 8 || r.h < 8 {
            return;
        }
        let x = r.x + ((u * (r.w - 1) as f64).round() as i32).clamp(2, r.w - 3);
        let y = r.y + ((v * (r.h - 1) as f64).round() as i32).clamp(2, r.h - 3);
        let result = if it.kind == Kind::Window && !it.address.is_empty() {
            hypr::eval(&format!(r#"hl.dispatch(hl.dsp.focus({{ window = "address:{}" }})) hl.dispatch(hl.dsp.cursor.move({{ x = {x}, y = {y} }}))"#, it.address))
        } else {
            hypr::focus_monitor_at(&it.display, x, y)
        };
        if let Err(e) = result {
            eprintln!("[desk] couldn't move the cursor to {}: {e:#}", it.display);
        }
        self.warp = Some((i, Instant::now()));
        self.desk_item = Some(i);
        self.prev = None;
    }

    // ---- the space: the world cursor ----

    /// `arrange` (Super+Alt+Q): out into the space where you look, or back onto a screen.
    pub fn toggle_arrange(&mut self) -> String {
        if let Some(m) = &self.mouse {
            m.warp(self.gaze);
            self.cursor = self.gaze;
            return "ok: the cursor where you look".into();
        }
        if self.mode == Mode::Space {
            self.leave_space(None);
            return "ok: back on a screen".into();
        }
        // The cursor where the real one was on its item, else where you look.
        let start = self
            .desk_item
            .and_then(|i| {
                let it = self.space.items.get(i)?;
                let (x, y) = hypr::cursor().ok()?;
                let r = it.rect;
                Some(it.at((x - r.x as f64) / r.w.max(1) as f64, (y - r.y as f64) / r.h.max(1) as f64))
            })
            .unwrap_or(self.gaze);
        if self.enter_space(start) {
            "ok: in the space".into()
        } else {
            "error: can't take the mouse".into()
        }
    }

    /// The mouse out into the space, its cursor at `at`.
    fn enter_space(&mut self, at: (f64, f64)) -> bool {
        // The real cursor onto the glasses' output, under the surface that takes it (only the
        // mouse: keys still go to the window that had them).
        if let Some(m) = self.view.lock().unwrap().monitors.iter().find(|m| m.name == self.glasses) {
            let _ = hypr::eval(&format!(r#"hl.dispatch(hl.dsp.cursor.move({{ x = {}, y = {} }}))"#, m.x + m.w / 2, m.y + m.h / 2));
        }
        if self.input.is_none() {
            match arrange_input::start(&self.glasses) {
                Ok(i) => self.input = Some(i),
                Err(e) => {
                    eprintln!("[desk] can't take the mouse: {e:#}");
                    return false;
                }
            }
        }
        if let Some(i) = &self.input {
            while i.rx.try_recv().is_ok() {}
            i.grab(true);
        }
        self.mode = Mode::Space;
        self.entered_at = Instant::now();
        self.cursor = at;
        self.drag = Drag::None;
        self.menu = None;
        self.exit = None;
        self.use_uv = None;
        self.bar_at = (self.gaze.0, self.gaze.1 - BAR_BELOW);
        (self.pull_mode, self.move_all) = (false, false);
        true
    }

    /// Back onto a screen: item `to` at (u, v), else the one under the cursor, else the nearest.
    fn leave_space(&mut self, to: Option<(usize, f64, f64)>) {
        if let Some(i) = &self.input {
            i.grab(false);
        }
        self.mode = Mode::Use;
        self.drag = Drag::None;
        self.menu = None;
        self.hover = None;
        (self.pull_mode, self.move_all) = (false, false);
        let (i, u, v) = match to.or_else(|| self.space.hit(self.cursor.0, self.cursor.1).map(|h| (h.index, h.u, h.v))) {
            Some((i, u, v)) => (Some(i), u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)),
            None => (self.nearest(self.cursor), 0.5, 0.5),
        };
        if let Some(i) = i {
            // The lock has to go before the cursor can move.
            std::thread::sleep(Duration::from_millis(12));
            self.send_cursor(i, u, v);
        }
    }

    /// A scripted mouse (`XR_WARP_SIM_MOUSE`): ctl `mouse move DX DY | down [B] | up [B] | click [B] |
    /// wheel N | key CODE 1|0`. Moves go in steps, as a mouse sends them.
    pub fn sim_mouse(&self, w: &[&str]) -> String {
        let Some(m) = &self.mouse else { return "error: no mouse".into() };
        let num = |i: usize| w.get(i).and_then(|s| s.parse::<f64>().ok());
        let btn = |i: usize| w.get(i).and_then(|s| s.parse::<u32>().ok()).unwrap_or(arrange_input::BUTTON_LEFT);
        let raws: Vec<mouse::Raw> = match w.first().copied() {
            Some("move") => {
                let (Some(dx), Some(dy)) = (num(1), num(2)) else { return "error: mouse move DX DY".into() };
                let n = (dx.abs().max(dy.abs()) / 8.0).ceil().max(1.0);
                (0..n as usize).map(|_| mouse::Raw::Motion(dx / n, dy / n)).collect()
            }
            Some("down") => vec![mouse::Raw::Button(btn(1), true)],
            Some("up") => vec![mouse::Raw::Button(btn(1), false)],
            Some("click") => vec![mouse::Raw::Button(btn(1), true), mouse::Raw::Button(btn(1), false)],
            Some("wheel") => vec![mouse::Raw::Wheel(num(1).unwrap_or(1.0) * 120.0, 0.0)],
            Some("key") => vec![mouse::Raw::Key(num(1).unwrap_or(0.0) as u32, num(2).unwrap_or(1.0) != 0.0)],
            _ => return "error: mouse move DX DY | down [B] | up [B] | click [B] | wheel N | key CODE 1|0".into(),
        };
        for r in raws {
            if !m.inject(r) {
                return "error: not a simulated mouse (start with XR_WARP_SIM_MOUSE=1)".into();
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        "ok".into()
    }

    /// What the desk is doing, for tests (one line of JSON).
    pub fn state_json(&self) -> String {
        let items: Vec<Value> = self
            .space
            .items
            .iter()
            .map(|i| {
                serde_json::json!({
                    "name": i.name(), "display": i.display, "kind": format!("{:?}", i.kind), "address": i.address,
                    "yaw": i.yaw, "pitch": i.pitch, "width": i.width, "live": i.live(),
                    "rect": [i.rect.x, i.rect.y, i.rect.w, i.rect.h],
                    "corners": (0..4).map(|k| { let (y, p) = i.at((k & 1) as f64, (k >> 1) as f64); [y, p] }).collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::json!({
            "cursor": [self.cursor.0, self.cursor.1],
            "mode": format!("{:?}", self.mode),
            "owned_mouse": self.mouse.is_some(),
            "drag": format!("{:?}", self.drag),
            "carry": self.carry.as_ref().map(|c| c.title.clone()),
            "menu": self.menu.is_some(),
            "gaze": [self.gaze.0, self.gaze.1],
            "handles_for": self.handles_for(),
            "corner_hit": self.corner_hit(),
            "handles": self.handles_for().map(|i| self.handles(i).into_iter().map(|(h, c, _)| serde_json::json!({ "handle": format!("{h:?}"), "at": [c.0, c.1] })).collect::<Vec<_>>()),
            "bar_hit": self.bar_hit().is_some(),
            "items": items,
            // Each capture running: its frames so far and their size.
            "captures": self.caps.iter().map(|(n, (sh, _))| {
                let sh = sh.lock().unwrap();
                (n.clone(), serde_json::json!({ "frames": sh.frames, "size": [sh.width, sh.height] }))
            }).collect::<serde_json::Map<String, Value>>(),
        })
        .to_string()
    }

    /// Events as if from the space's input.
    pub fn inject(&mut self, evs: Vec<Ev>) -> String {
        if self.mode != Mode::Space && self.mouse.is_none() {
            return "error: not in the space".into();
        }
        self.injected.extend(evs);
        "ok".into()
    }

    // ---- the mouse, ours: one cursor, always in the space ----

    fn pointer(&mut self, view: &View) {
        // Hyprland's cursor moved by something else (a touchpad, a bind, an app): ours goes there.
        if !self.synced || self.resync_at.elapsed() > Duration::from_millis(250) {
            self.resync_at = Instant::now();
            let (put, still) = self.mouse.as_ref().map(|m| m.last_put()).unwrap_or((None, Duration::ZERO));
            if !self.synced || (still > Duration::from_millis(300) && self.fwd_left.is_none() && matches!(self.drag, Drag::None)) {
                if let Ok((x, y)) = hypr::cursor() {
                    let moved = put.is_none_or(|(px, py)| (px - x).abs() > 2.0 || (py - y).abs() > 2.0);
                    let on = self.space.items.iter().position(|it| it.live() && it.rect.w > 8 && it.rect.contains(x, y));
                    if moved {
                        if let Some(i) = on {
                            let it = &self.space.items[i];
                            let r = it.rect;
                            let at = it.at((x - r.x as f64) / r.w as f64, (y - r.y as f64) / r.h as f64);
                            self.cursor = at;
                            self.mode = Mode::Use;
                            if let Some(m) = &self.mouse {
                                m.warp(at);
                            }
                            self.synced = true;
                        } else if !self.synced {
                            self.cursor = self.gaze;
                            if let Some(m) = &self.mouse {
                                m.warp(self.gaze);
                            }
                            self.synced = true;
                        }
                    }
                }
            }
        }
        // Scripted events (`xr-warp --send`), as the desk's own.
        let injected: Vec<Ev> = std::mem::take(&mut self.injected);
        let mut evs: Vec<MEv> = vec![];
        for e in injected {
            match e {
                Ev::Motion(dx, dy) => {
                    let k = self.space.k.max(0.005);
                    let at = (space::wrap(self.cursor.0 + dx * k), (self.cursor.1 - dy * k).clamp(-80.0, 80.0));
                    if let Some(m) = &self.mouse {
                        m.warp(at);
                    }
                    evs.push(MEv::Motion { at, parked: true, window: false });
                }
                Ev::Button { button, pressed } => evs.push(MEv::Button { button, pressed, ours: true }),
                Ev::Wheel(n) => evs.push(MEv::Wheel(n)),
                Ev::Mods(m) => evs.push(MEv::Mods(m)),
                Ev::Closed => {}
            }
        }
        if let Some(m) = &self.mouse {
            evs.extend(m.rx.try_iter());
        }
        for e in evs {
            match e {
                MEv::Motion { at, parked, window } => {
                    self.cursor = at;
                    self.on_window = window;
                    let mode = if parked && !window { Mode::Space } else { Mode::Use };
                    if mode == Mode::Space && self.mode != Mode::Space {
                        self.entered_at = Instant::now();
                        let (dy, dp) = (space::wrap(self.gaze.0 - self.bar_at.0), self.gaze.1 - BAR_BELOW - self.bar_at.1);
                        if dy.abs() > BAR_FOLLOW.0 || dp.abs() > BAR_FOLLOW.1 || self.bar_at == (0.0, 0.0) {
                            self.bar_at = (self.gaze.0, self.gaze.1 - BAR_BELOW);
                        }
                    }
                    self.mode = mode;
                    self.dragging();
                }
                MEv::Button { button, pressed, ours: true } => self.button(button, pressed),
                MEv::Button { button, pressed, ours: false } => {
                    if button == arrange_input::BUTTON_LEFT {
                        if pressed {
                            self.fwd_left = Some(view.clients.iter().map(|c| (c.address.clone(), (c.x, c.y))).collect());
                        } else {
                            self.fwd_left = None;
                            if let Some(k) = self.carry.take() {
                                if let Some((_, at)) = k.out {
                                    eprintln!("[desk] {} dropped in the space", k.title);
                                    self.pull_out(&k.address, at);
                                }
                            }
                        }
                    }
                }
                MEv::Wheel(n) => self.wheel(n),
                MEv::Mods(m) => self.mods = m,
            }
        }
        self.carried(view);
        self.use_uv = if self.mode == Mode::Use { self.space.hit(self.cursor.0, self.cursor.1).map(|h| (h.index, h.u, h.v)) } else { None };
        if self.mode == Mode::Space {
            let (dy, dp) = (space::wrap(self.gaze.0 - self.bar_at.0), self.gaze.1 - BAR_BELOW - self.bar_at.1);
            if dy.abs() > BAR_FOLLOW.0 || dp.abs() > BAR_FOLLOW.1 {
                self.bar_at = (self.gaze.0, self.gaze.1 - BAR_BELOW);
            }
            self.hover = if self.menu.is_some() || self.bar_hit().is_some() || self.handle_hit().is_some() { None } else { self.space.hit(self.cursor.0, self.cursor.1) };
        } else {
            self.hover = None;
        }
        // What the mouse needs for the next events (only push a new Layout when something changed).
        let own = !matches!(self.drag, Drag::None) || self.menu.is_some() || self.pull_mode || self.move_all;
        let park = view.monitors.iter().find(|m| m.name == self.glasses).map(|m| (m.name.clone(), m.w / 2, m.h / 2));
        let zones = self.zones();
        if let Some(m) = &self.mouse {
            if self.layout_dirty || zones != self.last_zones || own != self.last_own || park != self.last_park {
                let layout = mouse::Layout::build(self.space.clone(), view.monitors.clone(), zones.clone(), own, park.clone());
                self.last_zones = zones;
                self.last_own = own;
                self.last_park = park;
                self.layout_dirty = false;
                m.set_layout(layout);
            } else {
                m.beat();
            }
        }
    }

    /// Cached static geometry of the 6-button toolbar: (width, height, spans).
    fn toolbar_geom() -> &'static ToolbarGeom {
        static GEOM: std::sync::OnceLock<ToolbarGeom> = std::sync::OnceLock::new();
        GEOM.get_or_init(|| {
            let tools: Vec<ui::Tool> = [
                "Add monitor", "Add window", "Pull out", "Move all", "Centre", "Level",
            ]
            .into_iter()
            .map(|l| ui::Tool { label: l.into(), key: String::new(), on: false, enabled: true, style: ui::ToolStyle::Plain })
            .collect();
            ui::toolbar_spans(&tools)
        })
    }

    /// Where the mouse is the desk's, not a screen's: the toolbar, the handles shown, the corners
    /// that resize, a menu.
    fn zones(&self) -> Vec<Zone> {
        let mut z = vec![];
        if self.mode != Mode::Space {
            return z;
        }
        let &(w, h, _) = Self::toolbar_geom();
        z.push(Zone { centre: self.bar_at, half: (w as f64 / ui::PX_PER_DEG / 2.0, h as f64 / ui::PX_PER_DEG / 2.0) });
        if let Some(i) = self.handles_for() {
            for (_, c, half) in self.handles(i) {
                z.push(Zone { centre: c, half });
            }
            let it = &self.space.items[i];
            // Just outside each corner (the screen's own corner stays the screen's).
            for k in 0..4usize {
                let (y, p) = it.at((k & 1) as f64, (k >> 1) as f64);
                let (sy, sp) = (if k & 1 == 1 { 1.0 } else { -1.0 }, if k >> 1 == 1 { -1.0 } else { 1.0 });
                z.push(Zone { centre: (space::wrap(y + sy * CORNER_GRAB / 2.0), p + sp * CORNER_GRAB / 2.0), half: (CORNER_GRAB / 2.0, CORNER_GRAB / 2.0) });
            }
        }
        if let Some(m) = &self.menu {
            let (w, h) = (ui::MENU_W as f64 / ui::PX_PER_DEG, ui::menu_height(&m.rows) as f64 / ui::PX_PER_DEG);
            z.push(Zone { centre: (m.at.0 + w / 2.0, m.at.1 - h / 2.0), half: (w / 2.0, h / 2.0) });
        }
        z
    }

    /// The corner of the item whose handles show, under the cursor and outside the item: (item, corner).
    fn corner_hit(&self) -> Option<(usize, usize)> {
        let i = self.handles_for()?;
        let it = &self.space.items[i];
        let (u, v) = it.uv(self.cursor.0, self.cursor.1);
        if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
            return None;
        }
        (0..4usize).find(|k| {
            let (y, p) = it.at((k & 1) as f64, (k >> 1) as f64);
            space::wrap(self.cursor.0 - y).abs() <= CORNER_GRAB && (self.cursor.1 - p).abs() <= CORNER_GRAB
        }).map(|k| (i, k))
    }

    /// A window dragged by Hyprland (a left button held from a screen, the active window floating and
    /// moved since): carried, and out in the space where the cursor is off every screen.
    fn carried(&mut self, view: &View) {
        let Some(before) = &self.fwd_left else {
            self.carry = None;
            return;
        };
        let active = view.clients.iter().find(|c| c.focus_history == 0 && c.floating && c.workspace > 0 && !is_ours(&c.monitor) && c.monitor != self.glasses);
        let Some(c) = active.filter(|c| before.get(&c.address).is_some_and(|p| *p != (c.x, c.y))) else {
            self.carry = None;
            return;
        };
        let over = self.space.hit(self.cursor.0, self.cursor.1).is_some();
        let out = if over {
            None
        } else {
            let since = self.carry.as_ref().filter(|k| k.address == c.address).and_then(|k| k.out.map(|o| o.0)).unwrap_or_else(Instant::now);
            Some((since, self.cursor))
        };
        let title = if c.class.is_empty() { c.title.clone() } else { c.class.clone() };
        if self.carry.is_none() {
            eprintln!("[desk] carrying {title}");
        }
        self.carry = Some(Carry { address: c.address.clone(), title, win: (c.x, c.y), cursor: self.cursor, out });
    }

    fn arrange(&mut self) {
        let Some(input) = &self.input else { return };
        // Until the pointer is locked, the real cursor can wander off the glasses' output (and be
        // seen on a screen): kept there.
        if !input.locked.load(std::sync::atomic::Ordering::Relaxed) {
            if let Ok((x, y)) = hypr::cursor() {
                let g = self.view.lock().unwrap().monitors.iter().find(|m| m.name == self.glasses).map(|m| Rect { x: m.x, y: m.y, w: m.w, h: m.h });
                if let Some(g) = g.filter(|g| !g.contains(x, y) || self.entered_at.elapsed() < Duration::from_millis(400)) {
                    let (cx, cy) = (g.x + g.w / 2, g.y + g.h / 2);
                    if (x - cx as f64).abs() > 2.0 || (y - cy as f64).abs() > 2.0 {
                        let _ = hypr::warp_cursor(cx, cy);
                    }
                }
            }
        }
        let mut evs: Vec<Ev> = std::mem::take(&mut self.injected);
        evs.extend(input.rx.try_iter());
        for e in evs {
            match e {
                Ev::Motion(dx, dy) => {
                    let k = self.space.k.max(0.005);
                    self.cursor.0 = space::wrap(self.cursor.0 + dx * k);
                    self.cursor.1 = (self.cursor.1 - dy * k).clamp(-80.0, 80.0);
                    self.dragging();
                    if let Some(to) = self.entering() {
                        self.leave_space(Some(to));
                        return;
                    }
                }
                Ev::Button { button, pressed } => self.button(button, pressed),
                Ev::Wheel(n) => self.wheel(n),
                Ev::Mods(m) => self.mods = m,
                Ev::Closed => {
                    self.input = None;
                    self.mode = Mode::Use;
                    return;
                }
            }
            if self.mode != Mode::Space {
                return;
            }
        }
        let (dy, dp) = (space::wrap(self.gaze.0 - self.bar_at.0), self.gaze.1 - BAR_BELOW - self.bar_at.1);
        if dy.abs() > BAR_FOLLOW.0 || dp.abs() > BAR_FOLLOW.1 {
            self.bar_at = (self.gaze.0, self.gaze.1 - BAR_BELOW);
        }
        self.hover = if self.menu.is_some() || self.bar_hit().is_some() || self.handle_hit().is_some() { None } else { self.space.hit(self.cursor.0, self.cursor.1) };
    }

    /// The cursor gone into a screen's content (not a corner, nothing held, no menu open): that
    /// screen and where on it.
    fn entering(&self) -> Option<(usize, f64, f64)> {
        if !matches!(self.drag, Drag::None) || self.menu.is_some() || self.pull_mode || self.move_all || self.bar_hit().is_some() || self.handle_hit().is_some() {
            return None;
        }
        let h = self.space.hit(self.cursor.0, self.cursor.1)?;
        if h.corner.is_some() {
            return None;
        }
        let it = &self.space.items[h.index];
        if it.rect.w < 8 {
            return None;
        }
        let (mu, mv) = (ENTER_IN / it.width.max(1.0), ENTER_IN / it.height().max(1.0));
        ((mu..=1.0 - mu).contains(&h.u) && (mv..=1.0 - mv).contains(&h.v)).then_some((h.index, h.u, h.v))
    }

    /// The item whose handles show: the one held, else the one whose menu is open, else the
    /// topmost the cursor is near.
    fn handles_for(&self) -> Option<usize> {
        if self.mode != Mode::Space {
            return None;
        }
        match self.drag {
            Drag::Move { i, .. } | Drag::Resize { i, .. } => return Some(i),
            Drag::Pending { i, .. } => return Some(i),
            _ => {}
        }
        if let Some(i) = self.menu.as_ref().and_then(|m| m.item) {
            return Some(i);
        }
        let c = self.cursor;
        (0..self.space.items.len()).rev().find(|i| {
            let it = &self.space.items[*i];
            if !it.live() {
                return false;
            }
            let ((y0, y1), (p0, p1)) = it.angles();
            let dy = space::wrap(c.0 - (y0 + y1) / 2.0).abs() - (y1 - y0) / 2.0;
            // Below it more (the bar is there), and beside it as far as the "+".
            dy <= NEAR + 1.2 && c.1 >= p0 - NEAR - 1.0 && c.1 <= p1 + NEAR
        })
    }

    /// Where item `i`'s handles are: (handle, centre, half size), degrees.
    fn handles(&self, i: usize) -> Vec<HandleBox> {
        let it = &self.space.items[i];
        let ((y0, y1), (p0, _)) = it.angles();
        let deg = |px: f32| px as f64 / ui::PX_PER_DEG;
        let (bw, bh, r) = (deg(ui::GRAB_W) / 2.0, deg(ui::GRAB_H) / 2.0, deg(ui::ROUND) / 2.0);
        let bar = (it.yaw, p0 - 0.9);
        let mut v = vec![
            (Handle::Bar, bar, (bw, bh.max(0.45))),
            (Handle::Close, (space::wrap(bar.0 - bw - 0.25 - r), bar.1), (r, r)),
            (Handle::More, (space::wrap(bar.0 + bw + 0.25 + r), bar.1), (r, r)),
        ];
        // "+" beside it, where there's room for a monitor.
        for side in [-1i8, 1] {
            let y = space::wrap(if side < 0 { y0 - 1.6 } else { y1 + 1.6 });
            if self.space.hit(y, it.pitch).is_none() {
                v.push((Handle::Add(side), (y, it.pitch), (r, r)));
            }
        }
        v
    }

    /// The handle under the cursor.
    fn handle_hit(&self) -> Option<(usize, Handle)> {
        let i = self.handles_for()?;
        let c = self.cursor;
        self.handles(i).into_iter().find(|(_, (y, p), (hw, hh))| space::wrap(c.0 - y).abs() <= *hw && (c.1 - p).abs() <= *hh).map(|(h, ..)| (i, h))
    }

    fn dragging(&mut self) {
        let (cy, cp) = self.cursor;
        match self.drag.clone() {
            Drag::Pending { i, at } => {
                if (space::wrap(cy - at.0).powi(2) + (cp - at.1).powi(2)).sqrt() > DRAG_DEGREES {
                    let it = &self.space.items[i];
                    self.drag = Drag::Move { i, off: (space::wrap(it.yaw - at.0), it.pitch - at.1) };
                    self.dragging();
                }
            }
            Drag::Move { i, off } => {
                let (y, p, with) = self.space.snap(i, space::wrap(cy + off.0), cp + off.1);
                let it = &mut self.space.items[i];
                it.yaw = y;
                it.pitch = p;
                self.snapped = with;
                self.layout_dirty = true;
            }
            Drag::Resize { i, anchor, corner } => {
                let it = &self.space.items[i];
                let aspect = it.px.0 as f64 / it.px.1.max(1) as f64;
                let (dx, dy) = (space::wrap(cy - anchor.0).abs(), (cp - anchor.1).abs());
                let w = dx.max(dy * aspect).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
                let mut sized = it.clone();
                sized.width = w;
                let h = sized.height();
                // The anchor is the opposite corner: the centre is half a size from it, toward the cursor.
                let sx = if corner & 1 == 1 { 1.0 } else { -1.0 };
                let sy = if corner >> 1 == 1 { -1.0 } else { 1.0 };
                let it = &mut self.space.items[i];
                it.width = w;
                it.yaw = space::wrap(anchor.0 + sx * w / 2.0);
                it.pitch = (anchor.1 + sy * h / 2.0).clamp(-space::MAX_PITCH, space::MAX_PITCH);
                self.layout_dirty = true;
            }
            Drag::All { last } => {
                let (dy, dp) = (space::wrap(cy - last.0), cp - last.1);
                for it in &mut self.space.items {
                    it.yaw = space::wrap(it.yaw + dy);
                    it.pitch = (it.pitch + dp).clamp(-space::MAX_PITCH, space::MAX_PITCH);
                }
                self.drag = Drag::All { last: self.cursor };
                self.layout_dirty = true;
            }
            Drag::None | Drag::Pull { .. } => {}
        }
    }

    fn button(&mut self, button: u32, pressed: bool) {
        let c = self.cursor;
        if !pressed {
            if button == arrange_input::BUTTON_LEFT {
                // A window dropped onto a screen: back onto that screen's workspace.
                if let Drag::Move { i, .. } = self.drag {
                    if let Some((t, ws)) = self.drop_target(i) {
                        let name = self.space.items[t].name();
                        self.drag = Drag::None;
                        self.snapped = None;
                        self.take_out_to(i, Some(ws));
                        self.say(format!("Onto {name}"));
                        return;
                    }
                }
                // Nothing left overlapping: a moved item steps clear, a resized one keeps its
                // corner and what it now covers steps aside.
                let clear = match self.drag {
                    Drag::Move { i, .. } => vec![i],
                    Drag::Resize { i, .. } => (0..self.space.items.len()).filter(|k| *k != i && self.space.overlap(i, *k)).collect(),
                    _ => vec![],
                };
                for k in clear {
                    let (y, p) = self.space.clear_of(k);
                    let it = &mut self.space.items[k];
                    (it.yaw, it.pitch) = (y, p);
                }
                if matches!(self.drag, Drag::Move { .. } | Drag::Resize { .. } | Drag::All { .. }) {
                    self.touch();
                }
                if let Drag::Pull { address, .. } = std::mem::replace(&mut self.drag, Drag::None) {
                    self.pull_out(&address, c);
                }
                self.drag = Drag::None;
                self.snapped = None;
            }
            return;
        }
        // A menu open: a click picks a row, or closes it.
        if let Some(m) = &self.menu {
            let row = self.menu_row(m, c);
            if button == arrange_input::BUTTON_LEFT {
                if let Some((r, x)) = row {
                    let (item, action) = (m.item, m.actions[r].clone());
                    self.menu_do(item, action, x);
                    return;
                }
            }
            self.menu = None;
            return;
        }
        if let Some(t) = self.bar_hit() {
            if button == arrange_input::BUTTON_LEFT {
                self.tool(t);
            }
            return;
        }
        if let Some((i, k)) = self.corner_hit().filter(|_| button == arrange_input::BUTTON_LEFT) {
            let i = self.raise(i);
            let it = &self.space.items[i];
            self.drag = Drag::Resize { i, anchor: it.at((1 - (k & 1)) as f64, (1 - (k >> 1)) as f64), corner: k };
            return;
        }
        if let Some((i, h)) = self.handle_hit() {
            if button == arrange_input::BUTTON_LEFT {
                self.handle(i, h);
            } else if button == arrange_input::BUTTON_RIGHT {
                self.open_options(i);
            }
            return;
        }
        match button {
            arrange_input::BUTTON_LEFT => {
                if self.move_all || self.mods & arrange_input::MOD_CTRL != 0 {
                    self.drag = Drag::All { last: c };
                    return;
                }
                let Some(h) = self.space.hit(c.0, c.1) else {
                    return;
                };
                if self.pull_mode || self.mods & arrange_input::MOD_SHIFT != 0 {
                    self.pull_mode = false;
                    match self.window_at(h.index, h.u, h.v) {
                        Some(w) => self.drag = Drag::Pull { address: w.address, title: if w.class.is_empty() { w.title } else { w.class } },
                        None => self.say("No window there to pull out"),
                    }
                    return;
                }
                // To the top: drawn over the rest while it moves.
                let i = self.raise(h.index);
                self.drag = match h.corner {
                    Some(k) => {
                        let it = &self.space.items[i];
                        Drag::Resize { i, anchor: it.at((1 - (k & 1)) as f64, (1 - (k >> 1)) as f64), corner: k }
                    }
                    None => Drag::Pending { i, at: c },
                };
            }
            arrange_input::BUTTON_RIGHT => {
                let item = self.space.hit(c.0, c.1).map(|h| h.index);
                self.open_menu(item);
            }
            _ => {}
        }
    }

    /// Window item `i`, held, over a screen (by the cursor): that screen, and the workspace it shows.
    fn drop_target(&self, i: usize) -> Option<(usize, i64)> {
        if self.space.items.get(i)?.kind != Kind::Window {
            return None;
        }
        let c = self.cursor;
        let t = (0..self.space.items.len()).rev().find(|k| {
            let it = &self.space.items[*k];
            if *k == i || !it.live() || it.kind == Kind::Window {
                return false;
            }
            let (u, v) = it.uv(c.0, c.1);
            (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)
        })?;
        let view = self.view.lock().unwrap();
        let ws = view.monitors.iter().find(|m| m.name == self.space.items[t].display)?.workspace;
        (ws > 0).then_some((t, ws))
    }

    /// A press on one of item `i`'s handles.
    fn handle(&mut self, i: usize, h: Handle) {
        match h {
            Handle::Bar => {
                let i = self.raise(i);
                let it = &self.space.items[i];
                self.drag = Drag::Move { i, off: (space::wrap(it.yaw - self.cursor.0), it.pitch - self.cursor.1) };
            }
            Handle::Close => {
                self.take_out(i);
            }
            Handle::More => self.open_options(i),
            Handle::Add(side) => self.add_beside(i, side),
        }
    }

    /// A new virtual monitor beside item `i` (left or right), level with it.
    fn add_beside(&mut self, i: usize, side: i8) {
        let base = self.space.items[i].clone();
        let mut it = Item::new(Kind::Virtual, "", "", NEW_PX, NEW_SCALE);
        it.width = (NEW_PX.0 as f64 / NEW_SCALE * self.space.k).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
        it.curved = base.curved;
        let ((y0, y1), _) = base.angles();
        let gap = space::SNAP_GAP + it.width / 2.0;
        it.yaw = space::wrap(if side < 0 { y0 - gap } else { y1 + gap });
        it.pitch = base.pitch;
        self.space.items.push(it);
        let n = self.space.items.len() - 1;
        let (y, p) = self.space.clear_of(n);
        (self.space.items[n].yaw, self.space.items[n].pitch) = (y, p);
        let name = self.new_name(Kind::Virtual);
        self.open(n, name, None);
        self.say("Monitor added");
    }

    /// Item `i` moved to the end of the list (drawn last, found first); its new index.
    fn raise(&mut self, i: usize) -> usize {
        let it = self.space.items.remove(i);
        self.space.items.push(it);
        let last = self.space.items.len() - 1;
        let remap = |idx: usize| -> usize {
            if idx == i {
                last
            } else if idx > i {
                idx - 1
            } else {
                idx
            }
        };
        self.desk_item = self.desk_item.map(remap);
        self.snapped = self.snapped.map(remap);
        self.use_uv = self.use_uv.map(|(d, u, v)| (remap(d), u, v));
        self.exit = self.exit.map(|(d, e, a, t)| (remap(d), e, a, t));
        if let Some(m) = &mut self.menu {
            m.item = m.item.map(remap);
        }
        self.layout_dirty = true;
        last
    }

    /// An item made bigger or smaller about its centre; what it then covers steps aside.
    fn grow(&mut self, i: usize, f: f64) {
        let it = &mut self.space.items[i];
        it.width = (it.width * f).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
        for k in 0..self.space.items.len() {
            if k != i && self.space.overlap(i, k) {
                let (y, p) = self.space.clear_of(k);
                (self.space.items[k].yaw, self.space.items[k].pitch) = (y, p);
            }
        }
        self.touch();
    }

    fn wheel(&mut self, notches: f64) {
        if self.bar_hit().is_some() || self.handle_hit().is_some() {
            return;
        }
        let f = 1.08f64.powf(-notches);
        match self.space.hit(self.cursor.0, self.cursor.1) {
            Some(h) => {
                let it = &mut self.space.items[h.index];
                it.width = (it.width * f).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
            }
            None => {
                self.space.zoom(1.1f64.powf(-notches));
            }
        }
        self.touch();
    }

    /// Curves an item round you side to side, or flattens it: the same angle wide.
    fn curve(&mut self, i: usize) {
        let it = &mut self.space.items[i];
        it.curved = !it.curved;
        let msg = if it.curved { "Curved" } else { "Flat" };
        self.say(msg);
        self.touch();
    }

    fn tools(&self) -> Vec<(ui::Tool, Tool)> {
        use ui::ToolStyle::*;
        let b = |label: &str, on: bool, t| (ui::Tool { label: label.into(), key: String::new(), on, enabled: true, style: Plain }, t);
        vec![
            b("Add monitor", false, Tool::AddMonitor),
            b("Add window", false, Tool::AddWindow),
            b("Pull out", self.pull_mode, Tool::Pull),
            b("Move all", self.move_all, Tool::MoveAll),
            b("Centre", false, Tool::Centre),
            b("Level", false, Tool::Level),
        ]
    }

    /// Item `i`'s options, opened under its ••• (above it when that's low in view).
    fn open_options(&mut self, i: usize) {
        let more = self.handles(i).into_iter().find(|h| h.0 == Handle::More);
        self.open_menu(Some(i));
        let Some((_, (y, p), (hw, hh))) = more else { return };
        let gaze = self.gaze.1;
        if let Some(m) = self.menu.as_mut() {
            let h = ui::menu_height(&m.rows) as f64 / ui::PX_PER_DEG;
            let below = p - hh - 0.3;
            let top = if below - h < gaze - BAR_BELOW + 1.5 { p + hh + 0.3 + h } else { below };
            m.at = (y - hw, top);
        }
    }

    /// The toolbar button under the cursor (uses cached static toolbar geometry: zero allocs).
    fn bar_hit(&self) -> Option<usize> {
        let (w, h, spans) = Self::toolbar_geom();
        let (hw, hh) = (*w as f64 / ui::PX_PER_DEG / 2.0, *h as f64 / ui::PX_PER_DEG / 2.0);
        let surface = space::Surface::new((self.bar_at.0 - hw, self.bar_at.0 + hw), (self.bar_at.1 - hh, self.bar_at.1 + hh), false);
        let (u, v) = surface.hit(space::direction(self.cursor.0, self.cursor.1))?;
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return None;
        }
        ui::toolbar_hit_spans(*h, spans, (u * *w as f64) as f32, (v * *h as f64) as f32)
    }

    fn tool(&mut self, n: usize) {
        let Some((_, t)) = self.tools().get(n).cloned() else { return };
        // New things go above the toolbar, where you look.
        let here = self.gaze;
        match t {
            Tool::AddMonitor => self.add_virtual(here),
            Tool::AddWindow => {
                let r = self.add_window(None, here);
                if r.starts_with("error") {
                    self.say(r.trim_start_matches("error: ").to_string());
                }
            }
            Tool::Pull => {
                self.pull_mode = !self.pull_mode;
                self.move_all = false;
                if self.pull_mode {
                    self.say("Drag a window out of a screen");
                }
            }
            Tool::MoveAll => {
                self.move_all = !self.move_all;
                self.pull_mode = false;
                if self.move_all {
                    self.say("Drag anywhere to move everything");
                }
            }
            Tool::Centre => {
                self.space.centre_at(self.gaze.0, self.gaze.1);
                self.say("Centred where you look");
                self.touch();
            }
            Tool::Level => self.level(),
        }
    }

    /// The toolbar and the line of hints above it.
    fn bar_sprites(&self) -> Vec<Sprite> {
        let tools: Vec<ui::Tool> = self.tools().into_iter().map(|t| t.0).collect();
        let hover = self.bar_hit();
        let &(_, h, _) = Self::toolbar_geom();
        let bar = ui::toolbar(&tools, hover).at(self.bar_at.0, self.bar_at.1);
        let hint = if self.pull_mode {
            "Press on a window inside a screen and drag it out"
        } else if self.move_all {
            "Drag anywhere to move everything"
        } else {
            return vec![bar];
        };
        let top = self.bar_at.1 + h as f64 / ui::PX_PER_DEG / 2.0;
        vec![bar, ui::pill(hint, 24.0).at(self.bar_at.0, top + 0.65)]
    }

    /// Levels the view (main recentres and calls `level_at`).
    fn level(&mut self) {
        crate::LEVEL.store(true, Ordering::Relaxed);
    }

    /// Everything moved up or down by `pitch` (where you look): what was straight ahead is at your
    /// eyes' height.
    pub fn level_at(&mut self, pitch: f64) {
        for it in &mut self.space.items {
            it.pitch = (it.pitch + pitch).clamp(-space::MAX_PITCH, space::MAX_PITCH);
        }
        self.touch();
        self.say("Levelled where you look");
    }

    // ---- the menu ----

    fn open_menu(&mut self, item: Option<usize>) {
        let mut rows = vec![];
        let mut actions = vec![];
        let mut push = |r: Row, a: Action| {
            rows.push(r);
            actions.push(a);
        };
        match item {
            Some(i) => {
                let it = &self.space.items[i];
                push(Row::Header(it.name()), Action::None);
                push(Row::Separator, Action::None);
                for (w, h, note) in space::RESOLUTIONS {
                    push(Row::Choice { label: format!("{w} × {h}"), note: note.into(), checked: it.px == (w, h) }, Action::Resolution(w, h));
                }
                push(Row::Separator, Action::None);
                push(Row::Stepper { label: "Scale".into(), value: format!("{}×", trim(it.scale)) }, Action::Scale);
                push(Row::Stepper { label: "Size".into(), value: format!("{:.0}°", it.width) }, Action::Size);
                push(Row::Choice { label: "Curved".into(), note: "C".into(), checked: it.curved }, Action::Curve);
                push(Row::Separator, Action::None);
                push(Row::Action { label: "Bring to where I look".into(), destructive: false }, Action::BringHere);
                if it.kind != Kind::Window {
                    push(Row::Action { label: "Pull a window out of it".into(), destructive: false }, Action::PullOut);
                }
                push(Row::Separator, Action::None);
                let out = match it.kind {
                    Kind::Window => "Back to the monitors",
                    _ => "Take out",
                };
                push(Row::Action { label: out.into(), destructive: it.kind != Kind::Window }, Action::TakeOut);
            }
            None => {
                push(Row::Header("Space".into()), Action::None);
                push(Row::Separator, Action::None);
                push(Row::Action { label: "Add a virtual monitor here".into(), destructive: false }, Action::AddVirtual);
                push(Row::Action { label: "Add the last window here".into(), destructive: false }, Action::AddWindow);
                push(Row::Action { label: "Centre everything here".into(), destructive: false }, Action::CentreHere);
            }
        }
        self.menu = Some(Menu { item, rows, actions, at: (self.cursor.0 + 0.6, self.cursor.1 - 0.6) });
    }

    /// The menu row under direction `c`, and the x across it (menu pixels).
    fn menu_row(&self, m: &Menu, c: (f64, f64)) -> Option<(usize, f32)> {
        let x = (space::wrap(c.0 - m.at.0) * ui::PX_PER_DEG) as f32;
        let y = ((m.at.1 - c.1) * ui::PX_PER_DEG) as f32;
        if !(0.0..ui::MENU_W).contains(&x) {
            return None;
        }
        ui::menu_rows(&m.rows).iter().position(|(top, h)| y >= *top && y < top + h).filter(|r| !matches!(m.actions[*r], Action::None)).map(|r| (r, x))
    }

    fn menu_do(&mut self, item: Option<usize>, action: Action, x: f32) {
        let at = self.menu.as_ref().map(|m| m.at).unwrap_or(self.cursor);
        match (item, action) {
            (Some(i), Action::Resolution(w, h)) => {
                let it = &mut self.space.items[i];
                it.px = (w, h);
                it.scale = space::clean_scale(w, h, it.scale);
                self.resized(i);
                self.reopen_menu(i);
                return;
            }
            (Some(i), Action::Scale) => {
                let it = &mut self.space.items[i];
                let stops = space::scale_stops(it.px.0, it.px.1);
                let up = x > ui::MENU_W - 100.0;
                let next = if up { stops.iter().find(|s| **s > it.scale + 1e-6) } else { stops.iter().rev().find(|s| **s < it.scale - 1e-6) };
                if let Some(s) = next {
                    it.scale = *s;
                    self.resized(i);
                }
                self.reopen_menu(i);
                return;
            }
            (Some(i), Action::Size) => {
                let up = x > ui::MENU_W - 100.0;
                self.grow(i, if up { 1.12 } else { 1.0 / 1.12 });
                self.reopen_menu(i);
                return;
            }
            (Some(i), Action::BringHere) => {
                let it = &mut self.space.items[i];
                (it.yaw, it.pitch) = (self.gaze.0, self.gaze.1.clamp(-space::MAX_PITCH, space::MAX_PITCH));
                let (y, p) = self.space.clear_of(i);
                (self.space.items[i].yaw, self.space.items[i].pitch) = (y, p);
                self.touch();
            }
            (Some(_), Action::PullOut) => {
                self.pull_mode = true;
                self.move_all = false;
                self.say("Drag a window out of the screen");
            }
            (Some(i), Action::Curve) => {
                self.curve(i);
                self.reopen_menu(i);
                return;
            }
            (Some(i), Action::TakeOut) => self.take_out(i),
            (_, Action::AddVirtual) => self.add_virtual((at.0 - 0.6, at.1 + 0.6)),
            (_, Action::AddWindow) => {
                let r = self.add_window(None, (at.0 - 0.6, at.1 + 0.6));
                if r.starts_with("error") {
                    self.say(r.trim_start_matches("error: ").to_string());
                }
            }
            (_, Action::CentreHere) => {
                self.space.centre_at(at.0, at.1);
                self.touch();
            }
            _ => {}
        }
        self.menu = None;
    }

    fn reopen_menu(&mut self, i: usize) {
        let at = self.menu.as_ref().map(|m| m.at);
        self.open_menu(Some(i));
        if let (Some(m), Some(at)) = (self.menu.as_mut(), at) {
            m.at = at;
        }
    }

    /// Its output to its new pixels and scale; everything parked again.
    fn resized(&mut self, i: usize) {
        let it = self.space.items[i].clone();
        self.say(format!("{} × {} at {}×", it.px.0, it.px.1, trim(it.scale)));
        let (name, px, scale) = (it.display.clone(), it.px, it.scale);
        if it.kind == Kind::Window {
            // Its window to the new size.
            if !it.address.is_empty() {
                let (w, h) = it.points();
                let rect = (0, 0, w.round() as i32, h.round() as i32);
                self.displays.send(Op::Place { address: it.address.clone(), rect, adopt: false });
                self.placed.insert(it.address.clone(), (Instant::now(), rect));
            }
            self.touch();
            return;
        }
        if !name.is_empty() {
            let at = self.parked.get(&name).copied().unwrap_or((it.rect.x, it.rect.y));
            self.displays.send(Op::Update { name, px, scale, at });
        }
        self.repark();
        self.touch();
    }

    // ---- adding and taking out ----

    /// The workspace a window goes to when it leaves the space: what the first monitor shows.
    fn fallback_ws(&self) -> i64 {
        let view = self.view.lock().unwrap();
        let first = self.space.items.iter().find(|i| i.kind == Kind::Monitor && i.live()).map(|i| i.display.clone());
        view.monitors.iter().find(|m| Some(&m.name) == first.as_ref()).or_else(|| view.monitors.iter().find(|m| !is_ours(&m.name) && m.name != self.glasses)).map(|m| m.workspace).unwrap_or(1)
    }

    /// Where a window leaving the space goes: its home, if that's a workspace on one of your
    /// monitors (not the glasses' output, not ours), else what the first monitor shows.
    fn safe_home(&self, home: i64) -> i64 {
        let fallback = self.fallback_ws();
        if home <= 0 {
            return fallback;
        }
        match hypr::workspaces() {
            Ok(ws) => match ws.iter().find(|w| w.id == home) {
                Some(w) if w.monitor == self.glasses || is_ours(&w.monitor) => fallback,
                _ => home,
            },
            Err(_) => home,
        }
    }

    pub fn take_out(&mut self, i: usize) {
        self.take_out_to(i, None);
    }

    /// Item `i` out of the space; a window onto workspace `to` (else its home).
    fn take_out_to(&mut self, i: usize, to: Option<i64>) {
        let it = self.space.items[i].clone();
        match it.kind {
            Kind::Window => {
                if !it.address.is_empty() {
                    let ws = to.unwrap_or_else(|| self.safe_home(it.home_ws));
                    self.displays.send(Op::Unplace { address: it.address.clone(), ws });
                }
                self.say(format!("{} back to the monitors", it.name()));
                self.forget(i);
                self.touch();
                return;
            }
            Kind::Virtual => {
                self.displays.send(Op::Close { name: it.display.clone(), home: None, fallback_ws: self.fallback_ws() });
                self.say("Virtual monitor taken out; its windows are on your monitor");
            }
            Kind::Monitor => {
                let others: Vec<usize> = self.space.items.iter().enumerate().filter(|(n, o)| *n != i && o.live() && o.kind != Kind::Window).map(|(n, _)| n).collect();
                if !crate::takeover::is_twin(&it.display) {
                    self.say("Real monitors stay while glasses mode is off");
                    return;
                }
                let Some(to) = others.into_iter().min_by(|a, b| {
                    let d = |o: &Item| space::wrap(o.yaw - it.yaw).powi(2) + (o.pitch - it.pitch).powi(2);
                    d(&self.space.items[*a]).total_cmp(&d(&self.space.items[*b]))
                }) else {
                    self.say("The last monitor stays");
                    return;
                };
                let to_name = self.space.items[to].display.clone();
                self.displays.send(Op::Retire { name: it.display.clone(), to: to_name.clone() });
                self.say(format!("{} taken out; its workspaces are on {}", it.key, self.space.items[to].key));
            }
        }
        if let Some(c) = self.caps.remove(&it.display) {
            c.1.store(false, Ordering::Relaxed);
        }
        self.parked.remove(&it.display);
        self.space.items.remove(i);
        self.on_item_removed(i);
        self.touch();
    }

    fn add_virtual(&mut self, at: (f64, f64)) {
        let mut it = Item::new(Kind::Virtual, "", "", NEW_PX, NEW_SCALE);
        it.width = (NEW_PX.0 as f64 / NEW_SCALE * self.space.k).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
        let (y, p) = self.space.free_place(it.width, it.height(), at.0, at.1);
        it.yaw = y;
        it.pitch = p;
        self.space.items.push(it);
        let i = self.space.items.len() - 1;
        let name = self.new_name(Kind::Virtual);
        self.open(i, name, None);
        self.say("Virtual monitor added");
    }

    /// A window into the space at `at` (the given one, else the one used last that isn't in it).
    /// The window shown at (u, v) on a screen item: a floating one over the tiled ones.
    fn window_at(&self, i: usize, u: f64, v: f64) -> Option<Client> {
        let it = &self.space.items[i];
        if it.kind == Kind::Window || it.display.is_empty() {
            return None;
        }
        let view = self.view.lock().unwrap();
        let ws = view.monitors.iter().find(|m| m.name == it.display)?.workspace;
        let r = it.rect;
        let (x, y) = (r.x as f64 + u * r.w as f64, r.y as f64 + v * r.h as f64);
        let mut under: Vec<&Client> = view
            .clients
            .iter()
            .filter(|c| c.workspace == ws && x >= c.x as f64 && x < (c.x + c.w) as f64 && y >= c.y as f64 && y < (c.y + c.h) as f64)
            .collect();
        under.sort_by_key(|c| (!c.floating, c.focus_history));
        under.first().map(|c| (*c).clone())
    }

    /// A window pulled out of a screen (Shift+drag): its own display, centred where it was dropped.
    fn pull_out(&mut self, address: &str, at: (f64, f64)) {
        let n = self.space.items.len();
        let r = self.add_window(Some(address), at);
        if r.starts_with("error") {
            self.say(r.trim_start_matches("error: ").to_string());
            return;
        }
        if self.space.items.len() > n || self.space.items.last().is_some_and(|i| i.address == address) {
            let i = self.space.items.len() - 1;
            (self.space.items[i].yaw, self.space.items[i].pitch) = (at.0, at.1.clamp(-space::MAX_PITCH, space::MAX_PITCH));
            let (y, p) = self.space.clear_of(i);
            (self.space.items[i].yaw, self.space.items[i].pitch) = (y, p);
            self.touch();
        }
    }

    pub fn add_window(&mut self, address: Option<&str>, at: (f64, f64)) -> String {
        let view = self.view.lock().unwrap().clone();
        let in_use: Vec<&str> = self.space.items.iter().map(|i| i.address.as_str()).filter(|a| !a.is_empty()).collect();
        let mut candidates: Vec<&Client> = view
            .clients
            .iter()
            .filter(|c| !c.class.is_empty() && !in_use.contains(&c.address.as_str()) && c.workspace_name != displays::SPACE_WS && (address.is_some() || c.monitor != self.glasses))
            .filter(|c| address.is_none_or(|a| a == c.address))
            .collect();
        candidates.sort_by_key(|c| c.focus_history);
        let Some(c) = candidates.first().map(|c| (*c).clone()) else {
            return "error: no window to add".into();
        };
        let mut it = Item::new(Kind::Window, &c.class, "", NEW_PX, NEW_SCALE);
        it.title = c.title.clone();
        it.address = c.address.clone();
        // Its home, where it goes back to: not a workspace on the glasses' output or one of ours
        // (it would be out of sight); the first monitor's then.
        it.home_ws = if c.monitor == self.glasses || is_ours(&c.monitor) || c.workspace <= 0 { 0 } else { c.workspace };
        it.width = (NEW_PX.0 as f64 / NEW_SCALE * self.space.k).clamp(space::MIN_WIDTH, space::MAX_WIDTH);
        let (y, p) = self.space.free_place(it.width, it.height(), at.0, at.1);
        it.yaw = y;
        it.pitch = p;
        // One saved for this app before, dormant: this window takes its place instead.
        if let Some(d) = self.space.items.iter().position(|i| i.kind == Kind::Window && i.dormant && i.key == c.class) {
            let saved = self.space.items.remove(d);
            self.on_item_removed(d);
            it.yaw = saved.yaw;
            it.pitch = saved.pitch;
            it.width = saved.width;
            it.curved = saved.curved;
            it.px = saved.px;
            it.scale = saved.scale;
        }
        self.space.items.push(it);
        let i = self.space.items.len() - 1;
        self.place_in_space(i);
        self.say(format!("{} into the space", self.space.items[i].name()));
        format!("ok: {} into the space", c.class)
    }

    /// `send` (Super+Alt+P): the active window into the space where you look, or, if it's in the
    /// space already, back to the monitors.
    pub fn send_active(&mut self) -> String {
        let Ok(Some(address)) = hypr::active_window() else { return "error: no active window".into() };
        if let Some(i) = self.space.items.iter().position(|it| it.kind == Kind::Window && it.address == address) {
            let name = self.space.items[i].name();
            self.take_out(i);
            return format!("ok: {name} back to the monitors");
        }
        self.add_window(Some(&address), self.gaze)
    }

    /// Windows home and our outputs gone (the end of a run).
    pub fn shutdown(&mut self) {
        if self.dirty.is_some() {
            self.save();
        }
        self.input = None;
        let fallback = self.fallback_ws();
        let all_ws = hypr::workspaces().unwrap_or_default();
        let homes: Vec<(String, i64)> = self.space.items.iter().filter(|i| i.kind == Kind::Window && !i.address.is_empty()).map(|i| (i.address.clone(), i.home_ws)).collect();
        for (address, home) in homes {
            let ws = if home <= 0 {
                fallback
            } else {
                match all_ws.iter().find(|w| w.id == home) {
                    Some(w) if w.monitor == self.glasses || is_ours(&w.monitor) => fallback,
                    _ => home,
                }
            };
            self.displays.send(Op::Unplace { address, ws });
        }
        self.displays.send(Op::CloseSpace { fallback_ws: fallback });
        let ours: Vec<Item> = self.space.items.iter().filter(|i| i.kind == Kind::Virtual && is_ours(&i.display)).cloned().collect();
        for it in ours {
            let home = (!it.address.is_empty()).then(|| (it.address.clone(), it.home_ws));
            self.displays.send(Op::Close { name: it.display.clone(), home, fallback_ws: fallback });
        }
        for (_, (_, alive)) in self.caps.drain() {
            alive.store(false, Ordering::Relaxed);
        }
        // Let the displays thread finish.
        let end = Instant::now() + Duration::from_secs(4);
        while Instant::now() < end && self.displays.states.lock().unwrap().keys().any(|n| is_ours(n)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        displays::unbare_all();
    }

    // ---- drawing ----

    pub fn scene(&self, glasses_menu: Option<Sprite>) -> Scene {
        let mut sc = Scene::default();
        let arranging = self.mode == Mode::Space;
        let handles = self.handles_for();
        for (i, it) in self.space.items.iter().enumerate() {
            if !it.live() {
                continue;
            }
            let (yaw, pitch) = it.angles();
            // A display just opened shows a calm panel until its picture has settled (the output's
            // first frames, the wallpaper and bar coming in), then its picture fades in.
            let shown = match (self.caps.get(&it.display), self.revealed.get(&it.display)) {
                (Some(_), _) if it.empty => 1.0,
                (Some(_), Some(t)) => (t.elapsed().as_secs_f64() - SETTLE.as_secs_f64()) / FADE_IN.as_secs_f64(),
                _ => 0.0,
            }
            .clamp(0.0, 1.0) as f32;
            if shown < 1.0 {
                sc.items.push(DrawItem { name: format!("{}~panel", uid(it)), yaw, pitch, curved: it.curved, source: self.panel.clone(), radius: RADIUS, blank: false, alpha: 1.0, crop: None });
                if shown == 0.0 && !it.empty {
                    sc.sprites.push(ui::pill("Opening…", 24.0).at(it.yaw, it.pitch));
                }
            }
            if let Some((src, _)) = self.caps.get(&it.display).filter(|_| shown > 0.0) {
                sc.items.push(DrawItem { name: uid(it), yaw, pitch, curved: it.curved, source: src.clone(), radius: RADIUS, blank: it.empty, alpha: shown, crop: None });
            }
            if it.empty {
                sc.sprites.push(ui::caption("Empty", "Open an app with the cursor here").at(it.yaw, it.pitch));
            }
            // Its outline only while it's the one near the cursor (or held, or empty).
            let near = handles == Some(i);
            let dragged = matches!(self.drag, Drag::Move { i: d, .. } | Drag::Resize { i: d, .. } if d == i);
            let snapped = self.snapped == Some(i);
            if near || dragged || snapped || it.empty {
                let corner_hot = self.hover.is_some_and(|h| h.index == i && h.corner.is_some());
                let color = if dragged || snapped {
                    ui::ACCENT
                } else if corner_hot {
                    [1.0, 1.0, 1.0, 0.9]
                } else {
                    [1.0, 1.0, 1.0, 0.3]
                };
                let corner_width = if near || dragged { if corner_hot || matches!(self.drag, Drag::Resize { .. }) { 0.6 } else { 0.42 } } else { 0.12 };
                sc.chrome.push(Chrome { yaw, pitch, curved: it.curved, radius: RADIUS, width: 0.1, corner_width, corner_len: space::CORNER_DEGREES, color });
            }
        }
        // A window held over a screen: that screen lit, and what a drop does.
        if let Drag::Move { i, .. } = self.drag {
            if let Some((t, _)) = self.drop_target(i) {
                let it = &self.space.items[t];
                let (yaw, pitch) = it.angles();
                sc.chrome.push(Chrome { yaw, pitch, curved: it.curved, radius: RADIUS, width: 0.2, corner_width: 0.2, corner_len: space::CORNER_DEGREES, color: ui::ACCENT });
                sc.sprites.push(ui::pill(&format!("Release to put it on {}", it.name()), 24.0).at(self.cursor.0, self.cursor.1 + 1.4));
            }
        }
        // The handles of the item near the cursor.
        if let Some(i) = handles {
            let lit = self.handle_hit().map(|h| h.1);
            let held = matches!(self.drag, Drag::Move { i: d, .. } if d == i);
            let menu_open = self.menu.as_ref().is_some_and(|m| m.item == Some(i));
            for (h, (y, p), _) in self.handles(i) {
                let on = lit == Some(h);
                let sprite = match h {
                    Handle::Bar => ui::grab_bar(on || held),
                    Handle::Close => ui::round_button(ui::Glyph::Close, on),
                    Handle::More => ui::round_button(ui::Glyph::More, on || menu_open),
                    Handle::Add(_) => ui::round_button(ui::Glyph::Plus, on),
                };
                if held && h != Handle::Bar {
                    continue;
                }
                sc.sprites.push(sprite.at(y, p));
            }
        }
        // On a screen, near its foot: its bar, a hint that going down there brings it out.
        if let (Mode::Use, Some((i, _, v))) = (self.mode, self.use_uv) {
            if v > 0.9 && self.space.items.get(i).is_some_and(|it| it.live()) {
                if let Some((_, (y, p), _)) = self.handles(i).into_iter().find(|h| h.0 == Handle::Bar) {
                    sc.sprites.push(ui::grab_bar(false).at(y, p));
                }
            }
        }
        if let Some(m) = &self.menu {
            let (hover, hx) = self.menu_row(m, self.cursor).map(|(r, x)| (Some(r), x)).unwrap_or((None, 0.0));
            sc.sprites.push(ui::menu(&m.rows, hover, hx).top_left(m.at.0, m.at.1));
        }
        if let Some((t, _, at)) = &self.toast {
            sc.sprites.push(ui::pill(t, 24.0).at(at.0, at.1 - BAR_BELOW + 3.6));
        }
        if let Some(s) = glasses_menu {
            sc.sprites.push(s);
        }
        let landing = match (&self.drag, &self.carry) {
            // Where it will land: a display of the default size, centred on the cursor, or beyond the edge.
            (Drag::Pull { title, .. }, _) => Some((title.clone(), self.cursor)),
            (_, Some(Carry { title, out: Some((since, at)), .. })) if since.elapsed() >= CARRY_DWELL => Some((format!("{title} · release to place it here"), *at)),
            _ => None,
        };
        if let Some((title, at)) = landing {
            let ghost = self.ghost(at.0, at.1);
            let title = &title;
            let (yaw, pitch) = ghost.angles();
            sc.chrome.push(Chrome { yaw, pitch, curved: false, radius: RADIUS, width: 0.15, corner_width: 0.55, corner_len: space::CORNER_DEGREES, color: ui::ACCENT });
            sc.sprites.push(ui::pill(title, 24.0).at(ghost.yaw, ghost.pitch));
        }
        if arranging {
            sc.sprites.extend(self.bar_sprites());
        }
        if arranging || (self.mouse.is_some() && self.on_window) {
            // The system's own arrow, its size: 24 points where it is.
            sc.sprites.push(ui::arrow((24.0 * self.space.k * ui::PX_PER_DEG) as f32).top_left(self.cursor.0, self.cursor.1));
        }
        sc
    }
}

fn trim(s: f64) -> String {
    let t = format!("{s:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_string()
}
