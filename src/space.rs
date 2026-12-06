//! The space around you, as xreal-spatial-desk keeps it (its `app.c`): items on a sphere round the
//! head, each facing you. An item is one of Hyprland's outputs shown where it was put:
//!
//! - a **monitor**: the twin of a real monitor (`XR-DP-7`, see `takeover`), with its workspaces;
//! - a **window** on a display of its own (`XR-W-n`, a headless output it fills, fullscreen for
//!   Hyprland only), or that display left empty when its app closed, for the next app opened there;
//! - a **virtual monitor** (`XR-V-n`): a desktop of its own, windows tile on it with its bar.
//!
//! Where an item is in Hyprland's layout doesn't matter: the outputs are parked in a row with gaps,
//! so the cursor can't step from one to the next by itself. Crossing is done here, by angles: at an
//! item's edge the cursor is sent on to the next item that way across the gap (`cross`).
//!
//! An item's place: the yaw and pitch of its centre (degrees: right of ahead, above the horizon) and
//! its width in degrees; its height follows its pixels' shape. Kept in `layout.json`.

use glam::{DQuat, DVec3};
use serde_json::{json, Value};

pub fn direction(yaw: f64, pitch: f64) -> DVec3 {
    let (y, p) = (yaw.to_radians(), pitch.to_radians());
    DVec3::new(y.sin() * p.cos(), p.sin(), -y.cos() * p.cos())
}

fn angles_of(d: DVec3) -> (f64, f64) {
    let d = d.normalize();
    (d.x.atan2(-d.z).to_degrees(), d.y.clamp(-1.0, 1.0).asin().to_degrees())
}

/// An item's surface, at distance 1: a flat panel facing you at (yaw, pitch), or curved round you
/// side to side (a cylinder about your up through you). `half` is its half-size: for a flat one
/// across and up (tangents of the half-angles), for a curved one across in radians and up.
#[derive(Clone, Copy, Debug)]
pub struct Surface {
    pub turn: DQuat,
    pub half: (f64, f64),
    pub curved: bool,
}

impl Surface {
    /// The surface spanning these angles through its centre (as `Item::angles` gives them).
    pub fn new(yaw: (f64, f64), pitch: (f64, f64), curved: bool) -> Surface {
        let (cy, cp) = ((yaw.0 + yaw.1) / 2.0, (pitch.0 + pitch.1) / 2.0);
        let (hw, hh) = (((yaw.1 - yaw.0) / 2.0).to_radians(), ((pitch.1 - pitch.0) / 2.0).to_radians());
        Surface { turn: facing(cy, cp), half: (if curved { hw } else { hw.tan() }, hh.tan()), curved }
    }
    /// The point at (u, v) (0..1 left to right, top to bottom).
    pub fn point(&self, u: f64, v: f64) -> DVec3 {
        let (x, y) = ((2.0 * u - 1.0) * self.half.0, (1.0 - 2.0 * v) * self.half.1);
        let local = if self.curved { DVec3::new(x.sin(), y, -x.cos()) } else { DVec3::new(x, y, -1.0) };
        self.turn * local
    }
    /// The (u, v) where direction `d` meets it; None when it doesn't (behind you, or edge on).
    pub fn hit(&self, d: DVec3) -> Option<(f64, f64)> {
        let l = self.turn.inverse() * d;
        let (x, y) = if self.curved {
            let r = (l.x * l.x + l.z * l.z).sqrt();
            if r < 1e-6 {
                return None;
            }
            (l.x.atan2(-l.z), l.y / r)
        } else {
            if -l.z < 1e-3 {
                return None;
            }
            (l.x / -l.z, l.y / -l.z)
        };
        Some(((x / self.half.0 + 1.0) / 2.0, (1.0 - y / self.half.1) / 2.0))
    }
}

/// Angular width of a surface of this aspect (height / width) and angular width, through its centre.
fn height_of(width: f64, aspect: f64, curved: bool) -> f64 {
    let hw = (width / 2.0).to_radians();
    let half_up = if curved { hw } else { hw.tan() } * aspect;
    2.0 * half_up.atan().to_degrees()
}

/// The turn that takes straight ahead to (yaw, pitch): an item's frame there.
pub fn facing(yaw: f64, pitch: f64) -> DQuat {
    DQuat::from_rotation_y(-yaw.to_radians()) * DQuat::from_rotation_x(pitch.to_radians())
}

pub const MAX_PITCH: f64 = 70.0;
pub const MIN_WIDTH: f64 = 6.0;
pub const MAX_WIDTH: f64 = 150.0;
/// How near a corner (degrees) the cursor grabs it to resize.
pub const CORNER_DEGREES: f64 = 2.2;
/// How far past an edge the cursor comes out on the next item.
const CROSS_DEGREES: f64 = 0.3;
/// The next item may be this far off to the side of the way the cursor went.
const SIDEWAYS_DEGREES: f64 = 20.0;
/// A dragged item's edge this near another's (degrees) snaps to it, side by side.
pub const SNAP_DEGREES: f64 = 1.5;
/// Side by side: this much black between them.
pub const SNAP_GAP: f64 = 0.4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Monitor,
    Window,
    Virtual,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Monitor => "monitor",
            Kind::Window => "window",
            Kind::Virtual => "virtual",
        }
    }
    fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "monitor" => Kind::Monitor,
            "window" => Kind::Window,
            "virtual" => Kind::Virtual,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// A rectangle in Hyprland's layout (logical pixels).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x as f64 && x < self.right() as f64 && y >= self.y as f64 && y < self.bottom() as f64
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub kind: Kind,
    /// A monitor's real output; a window's class (finds it again next run); a virtual monitor's id.
    pub key: String,
    /// A window's title when last seen (to choose among windows of one class).
    pub title: String,
    /// The window on a window's display, while it has one.
    pub address: String,
    /// Its output in Hyprland (`XR-DP-7`, `XR-W-1`); empty while it has none.
    pub display: String,
    pub yaw: f64,
    pub pitch: f64,
    pub width: f64,
    /// Curved round you side to side, not flat.
    pub curved: bool,
    /// Its output's pixels and scale.
    pub px: (u32, u32),
    pub scale: f64,
    /// From the layout, its window not open (yet): kept, not shown. The window goes there when it opens.
    pub dormant: bool,
    /// A window's display whose window closed: shown black with "Empty" until an app opens there.
    pub empty: bool,
    /// The workspace a window came from (it goes back there when taken out); 0: the first monitor's.
    pub home_ws: i64,
    /// Where Hyprland has its output now.
    pub rect: Rect,
}

impl Item {
    pub fn new(kind: Kind, key: &str, display: &str, px: (u32, u32), scale: f64) -> Item {
        Item {
            kind,
            key: key.into(),
            title: String::new(),
            address: String::new(),
            display: display.into(),
            yaw: 0.0,
            pitch: 0.0,
            width: 20.0,
            curved: false,
            px,
            scale,
            dormant: false,
            empty: false,
            home_ws: 0,
            rect: Rect::default(),
        }
    }
    pub fn height(&self) -> f64 {
        let aspect = if self.px.0 == 0 { 10.0 / 16.0 } else { self.px.1 as f64 / self.px.0 as f64 };
        height_of(self.width, aspect, self.curved)
    }
    pub fn surface(&self) -> Surface {
        let (y, p) = self.angles();
        Surface::new(y, p, self.curved)
    }
    /// Its extent in angles: (yaw left, yaw right), (pitch bottom, pitch top).
    pub fn angles(&self) -> ((f64, f64), (f64, f64)) {
        let (hw, hh) = (self.width / 2.0, self.height() / 2.0);
        ((self.yaw - hw, self.yaw + hw), (self.pitch - hh, self.pitch + hh))
    }
    /// Logical size of its output.
    pub fn points(&self) -> (f64, f64) {
        (self.px.0 as f64 / self.scale, self.px.1 as f64 / self.scale)
    }
    /// Shown (and reachable) now.
    pub fn live(&self) -> bool {
        !self.dormant && !self.display.is_empty()
    }
    /// The (u, v) on it (0..1 left to right, top to bottom) of direction (yaw, pitch); far outside
    /// (-9, -9) when the direction doesn't meet it.
    pub fn uv(&self, yaw: f64, pitch: f64) -> (f64, f64) {
        self.surface().hit(direction(yaw, pitch)).unwrap_or((-9.0, -9.0))
    }
    /// The direction of (u, v) on it.
    pub fn at(&self, u: f64, v: f64) -> (f64, f64) {
        let (y, p) = angles_of(self.surface().point(u, v));
        (wrap(y), p)
    }
    pub fn name(&self) -> String {
        match self.kind {
            Kind::Monitor => self.key.clone(),
            Kind::Window if self.empty => "Empty".into(),
            Kind::Window => {
                if self.title.is_empty() {
                    self.key.clone()
                } else {
                    let t: String = self.title.chars().take(40).collect();
                    format!("{} · {t}", pretty_class(&self.key))
                }
            }
            Kind::Virtual => "Virtual monitor".into(),
        }
    }
}

fn pretty_class(c: &str) -> String {
    let last = c.rsplit('.').next().unwrap_or(c);
    let mut s = last.to_string();
    if let Some(f) = s.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    s
}

/// Yaw into (-180, 180].
pub fn wrap(y: f64) -> f64 {
    let mut y = (y + 180.0).rem_euclid(360.0) - 180.0;
    if y <= -180.0 {
        y += 360.0;
    }
    y
}

/// What the cursor is over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub index: usize,
    /// 0 top-left, 1 top-right, 2 bottom-left, 3 bottom-right (u = k & 1, v = k >> 1).
    pub corner: Option<usize>,
    pub u: f64,
    pub v: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Space {
    pub items: Vec<Item>,
    /// Degrees per logical pixel (the monitor ahead's width over its points): a new display's
    /// points look the size they do on the monitors.
    pub k: f64,
}

impl Space {
    /// The item under direction (yaw, pitch): the last drawn (topmost) first; corners can be grabbed
    /// from a little outside.
    pub fn hit(&self, yaw: f64, pitch: f64) -> Option<Hit> {
        let dir = direction(yaw, pitch);
        let corner_r2 = CORNER_DEGREES * CORNER_DEGREES;
        for (i, it) in self.items.iter().enumerate().rev() {
            if !it.live() {
                continue;
            }
            let h_deg = it.height();
            let (hw, hh) = (it.width / 2.0, h_deg / 2.0);
            let surf = Surface::new((it.yaw - hw, it.yaw + hw), (it.pitch - hh, it.pitch + hh), it.curved);
            let (u, v) = surf.hit(dir).unwrap_or((-9.0, -9.0));
            let inside = (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v);
            // Fast bounding reject: skip corner trig when far away from this item.
            let mu = CORNER_DEGREES / it.width.max(1.0) + 0.15;
            let mv = CORNER_DEGREES / h_deg.max(1.0) + 0.15;
            let mut corner = None;
            if u >= -mu && u <= 1.0 + mu && v >= -mv && v <= 1.0 + mv {
                let mut best_d2 = corner_r2;
                for k in 0..4 {
                    let (cy, cp) = angles_of(surf.point((k & 1) as f64, (k >> 1) as f64));
                    let dy = wrap(yaw - wrap(cy));
                    let dp = pitch - cp;
                    let d2 = dy * dy + dp * dp;
                    if d2 < best_d2 {
                        best_d2 = d2;
                        corner = Some(k);
                    }
                }
            }
            if corner.is_some() || inside {
                return Some(Hit { index: i, corner, u, v });
            }
        }
        None
    }

    /// Off item `i` through `edge`, `along` it (0..1): the next item that way across any gap, and
    /// where on it the cursor comes out. Going left or right it may be a little to the side; up or
    /// down only one straight above or below (as xreal-spatial-desk).
    pub fn cross(&self, i: usize, edge: Edge, along: f64) -> Option<(usize, f64, f64)> {
        let from = &self.items[i];
        let (u, v) = match edge {
            Edge::Left => (0.0, along.clamp(0.0, 1.0)),
            Edge::Right => (1.0, along.clamp(0.0, 1.0)),
            Edge::Top => (along.clamp(0.0, 1.0), 0.0),
            Edge::Bottom => (along.clamp(0.0, 1.0), 1.0),
        };
        let (yaw0, pitch0) = from.at(u, v);
        let m = CROSS_DEGREES;
        let mut best: Option<(f64, usize, f64, f64)> = None;
        for (k, it) in self.items.iter().enumerate() {
            if k == i || !it.live() {
                continue;
            }
            let c = wrap(it.yaw - yaw0);
            let (hw, hh) = (it.width / 2.0, it.height() / 2.0);
            let (ylo, yhi, plo, phi) = (c - hw, c + hw, it.pitch - hh, it.pitch + hh);
            let py = pitch0.clamp(plo + m, phi - m);
            let yy = 0f64.clamp(ylo + m, yhi - m);
            let off_p = if pitch0 < plo { plo - pitch0 } else if pitch0 > phi { pitch0 - phi } else { 0.0 };
            let off_y = if 0.0 < ylo { ylo } else if 0.0 > yhi { -yhi } else { 0.0 };
            let (gap, side, ty, tp) = match edge {
                Edge::Left => {
                    if ylo > -m {
                        continue;
                    }
                    ((-yhi).max(0.0), off_p, (-m).min(yhi - m), py)
                }
                Edge::Right => {
                    if yhi < m {
                        continue;
                    }
                    (ylo.max(0.0), off_p, m.max(ylo + m), py)
                }
                Edge::Top => {
                    if phi < pitch0 + m {
                        continue;
                    }
                    ((plo - pitch0).max(0.0), off_y, yy, (pitch0 + m).max(plo + m))
                }
                Edge::Bottom => {
                    if plo > pitch0 - m {
                        continue;
                    }
                    ((pitch0 - phi).max(0.0), off_y, yy, (pitch0 - m).min(phi - m))
                }
            };
            if side > gap + SIDEWAYS_DEGREES || (matches!(edge, Edge::Top | Edge::Bottom) && side > 0.0) {
                continue;
            }
            let score = gap + 2.0 * side;
            if best.is_none_or(|b| score < b.0) {
                best = Some((score, k, yaw0 + ty, tp));
            }
        }
        let (_, k, ty, tp) = best?;
        let (tu, tv) = self.items[k].uv(ty, tp);
        Some((k, tu.clamp(0.0, 1.0), tv.clamp(0.0, 1.0)))
    }

    /// Item `i` moved to centre (yaw, pitch): snapped side by side with a neighbour whose edge is
    /// near (its top or middle lined up too, when near). The snapped centre, and the neighbour.
    pub fn snap(&self, i: usize, yaw: f64, pitch: f64) -> (f64, f64, Option<usize>) {
        let it = &self.items[i];
        let (hw, hh) = (it.width / 2.0, it.height() / 2.0);
        let (mut best_y, mut best_p, mut with) = (yaw, pitch, None);
        let mut best_d = SNAP_DEGREES;
        for (k, o) in self.items.iter().enumerate() {
            if k == i || !o.live() {
                continue;
            }
            let (ohw, ohh) = (o.width / 2.0, o.height() / 2.0);
            let c = o.yaw + wrap(yaw - o.yaw); // yaw on the same turn as o
            // Rows overlapping: left of it or right of it.
            let overlap_rows = (pitch - o.pitch).abs() < hh + ohh;
            let overlap_cols = wrap(yaw - o.yaw).abs() < hw + ohw;
            let mut try_at = |ny: f64, np: f64, d: f64| {
                if d < best_d {
                    best_d = d;
                    best_y = ny;
                    best_p = np;
                    with = Some(k);
                }
            };
            if overlap_rows {
                let right_of = o.yaw + ohw + SNAP_GAP + hw;
                let left_of = o.yaw - ohw - SNAP_GAP - hw;
                for target in [right_of, left_of] {
                    let d = (c - target).abs();
                    // Tops lined up, or middles, when near.
                    let tops = o.pitch + ohh - hh;
                    let np = if (pitch - tops).abs() < SNAP_DEGREES {
                        tops
                    } else if (pitch - o.pitch).abs() < SNAP_DEGREES {
                        o.pitch
                    } else {
                        pitch
                    };
                    try_at(wrap(target), np, d);
                }
            }
            if overlap_cols {
                let above = o.pitch + ohh + SNAP_GAP + hh;
                let below = o.pitch - ohh - SNAP_GAP - hh;
                for target in [above, below] {
                    let d = (pitch - target).abs();
                    let lefts = o.yaw - ohw + hw;
                    let ny = if (c - lefts).abs() < SNAP_DEGREES {
                        wrap(lefts)
                    } else if (c - o.yaw).abs() < SNAP_DEGREES {
                        o.yaw
                    } else {
                        yaw
                    };
                    try_at(ny, target, d);
                }
            }
        }
        (best_y, best_p.clamp(-MAX_PITCH, MAX_PITCH), with)
    }

    /// Items `a` and `b` overlap (both shown).
    pub fn overlap(&self, a: usize, b: usize) -> bool {
        let (x, y) = (&self.items[a], &self.items[b]);
        x.live() && y.live() && wrap(x.yaw - y.yaw).abs() < (x.width + y.width) / 2.0 && (x.pitch - y.pitch).abs() < (x.height() + y.height()) / 2.0
    }

    /// Item `i` put clear of any it overlaps: pushed out the shortest way, a gap from it. Its centre.
    pub fn clear_of(&self, i: usize) -> (f64, f64) {
        let it = &self.items[i];
        let (hw, hh) = (it.width / 2.0, it.height() / 2.0);
        let (mut yaw, mut pitch) = (it.yaw, it.pitch);
        for _ in 0..8 {
            let mut moved = false;
            for (k, o) in self.items.iter().enumerate() {
                if k == i || !o.live() {
                    continue;
                }
                let (ohw, ohh) = (o.width / 2.0, o.height() / 2.0);
                let dy = wrap(yaw - o.yaw);
                let dp = pitch - o.pitch;
                let (ox, oy) = (hw + ohw - dy.abs(), hh + ohh - dp.abs());
                if ox <= 0.0 || oy <= 0.0 {
                    continue;
                }
                if ox < oy {
                    yaw = wrap(yaw + dy.signum() * (ox + SNAP_GAP));
                } else {
                    pitch += if dp >= 0.0 { 1.0 } else { -1.0 } * (oy + SNAP_GAP);
                }
                moved = true;
            }
            if !moved {
                break;
            }
        }
        (yaw, pitch.clamp(-MAX_PITCH, MAX_PITCH))
    }

    /// A free place for a w x h (degrees) item near (yaw, pitch): there if nothing's there, else the
    /// nearest spot beside what's in the way.
    pub fn free_place(&self, w: f64, h: f64, yaw: f64, pitch: f64) -> (f64, f64) {
        let live: Vec<(f64, f64, f64, f64)> = self
            .items
            .iter()
            .filter(|o| o.live())
            .map(|o| (o.yaw, o.pitch, (w + o.width) / 2.0 + SNAP_GAP, (h + o.height()) / 2.0 + SNAP_GAP))
            .collect();
        let clear = |y: f64, p: f64| live.iter().all(|&(oy, op, min_y, min_p)| wrap(y - oy).abs() >= min_y || (p - op).abs() >= min_p);
        if clear(yaw, pitch) {
            return (wrap(yaw), pitch);
        }
        let pitch_lim = (MAX_PITCH - h / 2.0).max(0.0);
        // Spiral outwards in steps of 2 degrees.
        for r in 1..120 {
            let r = r as f64 * 2.0;
            let steps = (r * 2.0) as i32;
            let mut found: Option<(f64, f64, f64)> = None;
            for s in 0..steps {
                let a = s as f64 / steps as f64 * std::f64::consts::TAU;
                let (y, p) = (yaw + r * a.cos(), (pitch + r * a.sin()).clamp(-pitch_lim, pitch_lim));
                if clear(y, p) {
                    let d = (y - yaw).powi(2) + (p - pitch).powi(2);
                    if found.is_none_or(|f| d < f.2) {
                        found = Some((y, p, d));
                    }
                }
            }
            if let Some((y, p, _)) = found {
                return (wrap(y), p);
            }
        }
        (wrap(yaw), pitch)
    }

    /// Everything moved and grown about straight ahead by `f` (the wheel over empty space).
    pub fn zoom(&mut self, f: f64) {
        for it in &mut self.items {
            it.yaw = wrap(it.yaw * f);
            it.pitch = (it.pitch * f).clamp(-MAX_PITCH, MAX_PITCH);
            it.width = (it.width * f).clamp(MIN_WIDTH, MAX_WIDTH);
        }
    }

    /// Everything turned so the middle of it all is at (yaw, pitch).
    pub fn centre_at(&mut self, yaw: f64, pitch: f64) {
        let live: Vec<&Item> = self.items.iter().filter(|i| i.live()).collect();
        if live.is_empty() {
            return;
        }
        // The middle: of the items' extents, yaw taken about the first one's so wrapping is fine.
        let y0 = live[0].yaw;
        let (mut lo, mut hi, mut plo, mut phi) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for i in &live {
            let c = y0 + wrap(i.yaw - y0);
            lo = lo.min(c - i.width / 2.0);
            hi = hi.max(c + i.width / 2.0);
            plo = plo.min(i.pitch - i.height() / 2.0);
            phi = phi.max(i.pitch + i.height() / 2.0);
        }
        let (dy, dp) = (yaw - (lo + hi) / 2.0, pitch - (plo + phi) / 2.0);
        for it in &mut self.items {
            it.yaw = wrap(it.yaw + dy);
            it.pitch = (it.pitch + dp).clamp(-MAX_PITCH, MAX_PITCH);
        }
    }

    pub fn to_json(&self) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|i| {
                json!({
                    "kind": i.kind.as_str(), "key": i.key, "title": i.title,
                    "yaw": round3(i.yaw), "pitch": round3(i.pitch), "width": round3(i.width), "curved": i.curved,
                    "px": [i.px.0, i.px.1], "scale": (i.scale * 10000.0).round() / 10000.0,
                })
            })
            .collect();
        json!({ "version": 1, "items": items })
    }

    /// The items a layout file holds (monitors, windows, virtual monitors), none of them live yet.
    pub fn from_json(v: &Value) -> Vec<Item> {
        v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|j| {
                let kind = Kind::parse(j["kind"].as_str()?)?;
                let px = (j["px"][0].as_u64()? as u32, j["px"][1].as_u64()? as u32);
                let mut it = Item::new(kind, j["key"].as_str()?, "", px, j["scale"].as_f64().unwrap_or(1.0));
                it.title = j["title"].as_str().unwrap_or_default().into();
                it.yaw = wrap(j["yaw"].as_f64()?);
                it.pitch = j["pitch"].as_f64()?.clamp(-MAX_PITCH, MAX_PITCH);
                it.width = j["width"].as_f64()?.clamp(MIN_WIDTH, MAX_WIDTH);
                it.curved = j["curved"].as_bool().unwrap_or(false);
                it.dormant = kind == Kind::Window;
                Some(it)
            })
            .collect()
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// The scales Hyprland takes for a w x h output: a whole number of points each way (in 1/120ths,
/// Wayland's fractional steps), from 0.5 to 3.
pub fn scale_stops(w: u32, h: u32) -> Vec<f64> {
    (60..=360)
        .filter_map(|n| {
            let s = n as f64 / 120.0;
            let (lw, lh) = (w as f64 / s, h as f64 / s);
            ((lw - lw.round()).abs() < 1e-6 && (lh - lh.round()).abs() < 1e-6).then_some(s)
        })
        .collect()
}

/// The scale among `scale_stops` nearest `s`.
pub fn clean_scale(w: u32, h: u32, s: f64) -> f64 {
    scale_stops(w, h).into_iter().min_by(|a, b| (a / s).ln().abs().total_cmp(&(b / s).ln().abs())).unwrap_or(1.0)
}

/// Resolutions offered for a display (its right-click menu).
pub const RESOLUTIONS: [(u32, u32, &str); 7] = [
    (1280, 720, "720p"),
    (1920, 1080, "1080p"),
    (1920, 1200, "16:10"),
    (2560, 1440, "1440p"),
    (2560, 1600, "16:10"),
    (3440, 1440, "Ultrawide"),
    (3840, 2160, "4K"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn item(yaw: f64, pitch: f64, width: f64) -> Item {
        let mut i = Item::new(Kind::Monitor, "M", "XR-M", (1600, 1000), 1.0);
        i.yaw = yaw;
        i.pitch = pitch;
        i.width = width;
        i
    }

    #[test]
    fn crossing_goes_to_the_next_item_that_way_across_the_gap() {
        let s = Space { items: vec![item(0.0, 0.0, 32.0), item(40.0, 5.0, 16.0), item(-40.0, 0.0, 16.0), item(0.0, 30.0, 16.0)], k: 0.0 };
        assert_eq!(s.cross(0, Edge::Right, 0.5).map(|c| c.0), Some(1));
        assert_eq!(s.cross(0, Edge::Left, 0.5).map(|c| c.0), Some(2));
        assert_eq!(s.cross(0, Edge::Top, 0.5).map(|c| c.0), Some(3));
        assert_eq!(s.cross(0, Edge::Bottom, 0.5), None);
        // It comes out just inside the near edge, at the same height (clamped to the item).
        let (_, u, v) = s.cross(0, Edge::Right, 0.5).unwrap();
        assert!(u < 0.05, "{u}");
        assert!((0.0..=1.0).contains(&v));
    }

    #[test]
    fn crossing_works_behind_you() {
        let s = Space { items: vec![item(170.0, 0.0, 16.0), item(-170.0, 0.0, 16.0)], k: 0.0 };
        assert_eq!(s.cross(0, Edge::Right, 0.5).map(|c| c.0), Some(1));
        assert_eq!(s.cross(1, Edge::Left, 0.5).map(|c| c.0), Some(0));
    }

    #[test]
    fn hits_and_corners() {
        let s = Space { items: vec![item(0.0, 0.0, 32.0)], k: 0.0 };
        let h = s.hit(0.0, 0.0).unwrap();
        assert_eq!((h.index, h.corner), (0, None));
        assert!((h.u - 0.5).abs() < 1e-9 && (h.v - 0.5).abs() < 1e-9);
        // Just outside the top-right corner: grabbed by it.
        assert_eq!(s.hit(16.5, 10.5).unwrap().corner, Some(1));
        assert!(s.hit(30.0, 0.0).is_none());
    }

    #[test]
    fn snaps_side_by_side() {
        let s = Space { items: vec![item(0.0, 0.0, 32.0), item(35.0, 0.6, 32.0)], k: 0.0 };
        let (y, p, with) = s.snap(1, 33.0, 0.6);
        assert_eq!(with, Some(0));
        assert!((y - (16.0 + SNAP_GAP + 16.0)).abs() < 1e-9, "{y}");
        assert!(p.abs() < 1e-9, "tops lined up: {p}");
        // Far away: left where it is.
        assert_eq!(s.snap(1, 60.0, 0.0).2, None);
    }

    #[test]
    fn free_place_avoids_items() {
        let s = Space { items: vec![item(0.0, 0.0, 32.0)], k: 0.0 };
        let (y, p) = s.free_place(16.0, 10.0, 0.0, 0.0);
        assert!(y.abs() >= 24.0 || p.abs() >= 15.0, "{y} {p}");
        assert_eq!(s.free_place(16.0, 10.0, 60.0, 0.0), (60.0, 0.0));
        // Tall item (h > 2 * MAX_PITCH) must not panic in clamp.
        let (ty, tp) = s.free_place(20.0, 165.0, 0.0, 0.0);
        assert!(ty.is_finite() && tp.is_finite());
    }

    #[test]
    fn uv_and_at_round_trip_off_the_horizon() {
        let it = item(30.0, 45.0, 20.0);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.5, 0.5), (0.2, 0.9)] {
            let (y, p) = it.at(u, v);
            let (bu, bv) = it.uv(y, p);
            assert!((bu - u).abs() < 1e-9 && (bv - v).abs() < 1e-9, "{u},{v} -> {bu},{bv}");
        }
        assert!(((it.at(0.5, 0.5).0 - 30.0).abs()) < 1e-9);
        let mut c = it.clone();
        c.curved = true;
        for (u, v) in [(0.0, 0.0), (1.0, 1.0), (0.3, 0.6)] {
            let (y, p) = c.at(u, v);
            let (bu, bv) = c.uv(y, p);
            assert!((bu - u).abs() < 1e-9 && (bv - v).abs() < 1e-9, "curved {u},{v} -> {bu},{bv}");
        }
    }

    #[test]
    fn dropped_items_clear_what_they_overlap() {
        let mut sp = Space { items: vec![item(0.0, 0.0, 40.0), item(10.0, 15.0, 20.0)], k: 0.02 };
        let (y, p) = sp.clear_of(1);
        sp.items[1].yaw = y;
        sp.items[1].pitch = p;
        let (a, b) = (sp.items[0].angles(), sp.items[1].angles());
        assert!(b.1 .0 >= a.1 .1 - 1e-9, "{a:?} {b:?}");
        assert_eq!(y, 10.0);
    }

    #[test]
    fn layout_round_trips() {
        let mut w = Item::new(Kind::Window, "spotify", "XR-W-1", (1920, 1200), 1.5);
        w.yaw = -50.0;
        w.width = 24.0;
        let s = Space { items: vec![item(0.0, 0.0, 40.0), w], k: 0.0 };
        let back = Space::from_json(&s.to_json());
        assert_eq!(back.len(), 2);
        assert_eq!(back[1].key, "spotify");
        assert!(back[1].dormant, "windows wait for their window");
        assert_eq!((back[1].yaw, back[1].px, back[1].scale), (-50.0, (1920, 1200), 1.5));
    }

    #[test]
    fn scales_are_whole_points() {
        let s = scale_stops(1920, 1200);
        assert!(s.contains(&1.5) && s.contains(&1.0) && s.contains(&2.0));
        assert!(!s.iter().any(|v| (v - 1.75).abs() < 1e-9));
        assert_eq!(clean_scale(1920, 1200, 1.49), 1.5);
    }
}
