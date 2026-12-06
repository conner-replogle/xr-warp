//! The arrange mode's chrome, painted on the CPU into premultiplied RGBA and shown on the sphere like
//! an item: name pills, the right-click menu, toasts and the world cursor. Quiet, Apple-like: dark
//! glass, a hairline edge, light text, one accent blue.

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Painted at this many pixels per degree (the glasses show ~45): mipmaps keep it smooth.
pub const PX_PER_DEG: f64 = 64.0;
pub const ACCENT: [f32; 4] = [10.0 / 255.0, 132.0 / 255.0, 1.0, 1.0];

/// A picture to hang on the sphere: `key` names its content (the renderer keeps one texture per key).
#[derive(Clone)]
pub struct Sprite {
    pub key: String,
    pub rgba: Arc<Vec<u8>>,
    pub w: u32,
    pub h: u32,
    pub yaw: (f64, f64),
    pub pitch: (f64, f64),
}

impl Sprite {
    /// Centred at (yaw, pitch), at `PX_PER_DEG`.
    pub fn at(mut self, yaw: f64, pitch: f64) -> Sprite {
        let (hw, hh) = (self.w as f64 / PX_PER_DEG / 2.0, self.h as f64 / PX_PER_DEG / 2.0);
        self.yaw = (yaw - hw, yaw + hw);
        self.pitch = (pitch - hh, pitch + hh);
        self
    }
    /// Its top-left at (yaw, pitch).
    pub fn top_left(self, yaw: f64, pitch: f64) -> Sprite {
        let (w, h) = (self.w as f64 / PX_PER_DEG, self.h as f64 / PX_PER_DEG);
        self.at(yaw + w / 2.0, pitch - h / 2.0)
    }
}

/// Bounded CPU sprite cache so 60 Hz callers reuse painted RGBA buffers instead of re-rasterizing
/// megabytes of SDFs and glyphs every frame only for the renderer to hit its GPU texture cache.
struct SpriteCache {
    map: HashMap<String, (Sprite, u64)>,
    tick: u64,
}

const MAX_CACHED_SPRITES: usize = 64;

fn cached_sprite(key: String, paint: impl FnOnce(String) -> Sprite) -> Sprite {
    static CACHE: OnceLock<Mutex<SpriteCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(SpriteCache { map: HashMap::new(), tick: 0 }));
    {
        let mut c = cache.lock().unwrap();
        c.tick = c.tick.wrapping_add(1);
        let tick = c.tick;
        if let Some((sp, seen)) = c.map.get_mut(&key) {
            *seen = tick;
            return sp.clone();
        }
    }
    let sp = paint(key.clone());
    let mut c = cache.lock().unwrap();
    if c.map.len() >= MAX_CACHED_SPRITES {
        if let Some(oldest) = c.map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
            c.map.remove(&oldest);
        }
    }
    let tick = c.tick;
    c.map.insert(key, (sp.clone(), tick));
    sp
}

fn font() -> Option<&'static FontVec> {
    static F: OnceLock<Option<FontVec>> = OnceLock::new();
    F.get_or_init(|| crate::menu::system_font("sans")).as_ref()
}

#[derive(Clone, Copy)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
}

struct Canvas {
    px: Vec<f32>, // premultiplied RGBA
    w: usize,
    h: usize,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Canvas {
        Canvas { px: vec![0.0; w * h * 4], w, h }
    }
    /// Source-over a premultiplied colour with coverage `a`.
    #[inline]
    fn blend(&mut self, x: usize, y: usize, c: [f32; 4], a: f32) {
        let i = (y * self.w + x) * 4;
        let k = c[3] * a;
        let inv = 1.0 - k;
        self.px[i] = c[0] * k + self.px[i] * inv;
        self.px[i + 1] = c[1] * k + self.px[i + 1] * inv;
        self.px[i + 2] = c[2] * k + self.px[i + 2] * inv;
        self.px[i + 3] = k + self.px[i + 3] * inv;
    }
    /// A filled rounded rectangle, antialiased; `stroke` > 0: only its outline that wide.
    fn rounded(&mut self, rect: Rect, c: [f32; 4], stroke: f32) {
        let Rect { x: x0, y: y0, w, h, r } = rect;
        let (cx, cy) = (x0 + w * 0.5, y0 + h * 0.5);
        let (hx, hy) = (w * 0.5 - r, h * 0.5 - r);
        let (ymin, ymax) = (y0.floor().max(0.0) as usize, (y0 + h).ceil().max(0.0) as usize);
        let (xmin, xmax) = (x0.floor().max(0.0) as usize, (x0 + w).ceil().max(0.0) as usize);
        // For outlines, skip deep interior pixels that are guaranteed to have zero stroke coverage.
        let inner_x0 = (x0 + r.max(stroke + 2.0)).ceil() as usize;
        let inner_x1 = (x0 + w - r.max(stroke + 2.0)).floor().max(0.0) as usize;
        let inner_y0 = (y0 + r.max(stroke + 2.0)).ceil() as usize;
        let inner_y1 = (y0 + h - r.max(stroke + 2.0)).floor().max(0.0) as usize;
        let skip_inner = stroke > 0.0 && inner_x0 < inner_x1 && inner_y0 < inner_y1;
        for y in ymin..ymax.min(self.h) {
            let py = y as f32 + 0.5;
            let qy = (py - cy).abs() - hy;
            let row_inner = skip_inner && y >= inner_y0 && y < inner_y1;
            let mut x = xmin;
            let x_end = xmax.min(self.w);
            while x < x_end {
                if row_inner && x == inner_x0 {
                    x = inner_x1;
                    continue;
                }
                let px = x as f32 + 0.5;
                let qx = (px - cx).abs() - hx;
                let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
                let a = if stroke > 0.0 {
                    (0.5 - (d + stroke * 0.5).abs() + stroke * 0.5).clamp(0.0, 1.0)
                } else {
                    (0.5 - d).clamp(0.0, 1.0)
                };
                if a > 0.0 {
                    self.blend(x, y, c, a);
                }
                x += 1;
            }
        }
    }
    /// A filled polygon, antialiased (4×4 samples a pixel).
    fn polygon(&mut self, pts: &[(f32, f32)], c: [f32; 4]) {
        if pts.len() < 3 {
            return;
        }
        let (x0, x1) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
        let (y0, y1) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
        let inside = |x: f32, y: f32| {
            let mut odd = false;
            let mut j = pts.len() - 1;
            for i in 0..pts.len() {
                let (a, b) = (pts[i], pts[j]);
                if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
                    odd = !odd;
                }
                j = i;
            }
            odd
        };
        for y in (y0.floor().max(0.0) as usize)..(y1.ceil() as usize).min(self.h) {
            for x in (x0.floor().max(0.0) as usize)..(x1.ceil() as usize).min(self.w) {
                let mut n = 0;
                for sy in 0..4 {
                    for sx in 0..4 {
                        if inside(x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0) {
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    self.blend(x, y, c, n as f32 / 16.0);
                }
            }
        }
    }
    /// A round-capped line from (x0, y0) to (x1, y1), `w` wide, antialiased.
    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, w: f32, c: [f32; 4]) {
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let r = w / 2.0;
        let (minx, maxx) = (x0.min(x1) - r - 1.0, x0.max(x1) + r + 1.0);
        let (miny, maxy) = (y0.min(y1) - r - 1.0, y0.max(y1) + r + 1.0);
        for y in (miny.floor().max(0.0) as usize)..(maxy.ceil() as usize).min(self.h) {
            for x in (minx.floor().max(0.0) as usize)..(maxx.ceil() as usize).min(self.w) {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let t = (((px - x0) * dx + (py - y0) * dy) / len2).clamp(0.0, 1.0);
                let (qx, qy) = (x0 + t * dx - px, y0 + t * dy - py);
                let a = (r + 0.5 - (qx * qx + qy * qy).sqrt()).clamp(0.0, 1.0);
                if a > 0.0 {
                    self.blend(x, y, c, a);
                }
            }
        }
    }
    fn circle(&mut self, cx: f32, cy: f32, r: f32, c: [f32; 4], stroke: f32) {
        self.rounded(Rect { x: cx - r, y: cy - r, w: 2.0 * r, h: 2.0 * r, r }, c, stroke);
    }
    fn text_width(s: &str, size: f32) -> f32 {
        let Some(f) = font() else { return s.len() as f32 * size * 0.5 };
        let sf = f.as_scaled(PxScale::from(size));
        s.chars().map(|ch| sf.h_advance(f.glyph_id(ch))).sum()
    }
    fn text(&mut self, s: &str, size: f32, x: f32, baseline: f32, c: [f32; 4]) {
        let Some(f) = font() else { return };
        let scale = PxScale::from(size);
        let sf = f.as_scaled(scale);
        let mut cx = x;
        for ch in s.chars() {
            let id = f.glyph_id(ch);
            if let Some(o) = f.outline_glyph(id.with_scale_and_position(scale, point(cx, baseline))) {
                let b = o.px_bounds();
                o.draw(|gx, gy, cov| {
                    let (px, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
                    if px >= 0 && py >= 0 && (px as usize) < self.w && (py as usize) < self.h {
                        self.blend(px as usize, py as usize, c, cov.clamp(0.0, 1.0));
                    }
                });
            }
            cx += sf.h_advance(id);
        }
    }
    fn sprite(self, key: String) -> Sprite {
        let rgba: Vec<u8> = self.px.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8).collect();
        Sprite { key, rgba: Arc::new(rgba), w: self.w as u32, h: self.h as u32, yaw: (0.0, 0.0), pitch: (0.0, 0.0) }
    }
}

const GLASS: [f32; 4] = [0.11, 0.11, 0.12, 0.9];
const HAIRLINE: [f32; 4] = [1.0, 1.0, 1.0, 0.14];
const TEXT: [f32; 4] = [0.96, 0.96, 0.97, 1.0];
const SECONDARY: [f32; 4] = [0.6, 0.6, 0.64, 1.0];

/// A pill with one line of text (an item's name, a toast).
pub fn pill(text: &str, size: f32) -> Sprite {
    cached_sprite(format!("pill:{size}:{text}"), |key| {
        let pad = size * 0.8;
        let w = (Canvas::text_width(text, size) + 2.0 * pad).ceil() as usize + 2;
        let h = (size * 2.0).ceil() as usize;
        let mut c = Canvas::new(w, h);
        let rect = Rect { x: 1.0, y: 1.0, w: w as f32 - 2.0, h: h as f32 - 2.0, r: h as f32 / 2.0 - 1.0 };
        c.rounded(rect, GLASS, 0.0);
        c.rounded(rect, HAIRLINE, 1.0);
        c.text(text, size, pad + 1.0, h as f32 / 2.0 + size * 0.35, TEXT);
        c.sprite(key)
    })
}

/// The bar under an item while arranging: grab it to move the item.
pub const GRAB_W: f32 = 300.0;
pub const GRAB_H: f32 = 44.0;

pub fn grab_bar(lit: bool) -> Sprite {
    cached_sprite(format!("grab:{lit}"), |key| {
        let mut c = Canvas::new(GRAB_W as usize, GRAB_H as usize);
        let (w, h) = (GRAB_W - 40.0, 14.0);
        let rect = Rect { x: (GRAB_W - w) / 2.0, y: (GRAB_H - h) / 2.0, w, h, r: h / 2.0 };
        c.rounded(rect, [1.0, 1.0, 1.0, if lit { 0.92 } else { 0.42 }], 0.0);
        c.sprite(key)
    })
}

/// The round buttons beside the bar and the screens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Glyph {
    Close,
    More,
    Plus,
}

pub const ROUND: f32 = 52.0;

pub fn round_button(g: Glyph, lit: bool) -> Sprite {
    cached_sprite(format!("round:{g:?}:{lit}"), |key| {
        let s = ROUND;
        let mut c = Canvas::new(s as usize, s as usize);
        let m = s / 2.0;
        let fill = match (g, lit) {
            (Glyph::Close, true) => [1.0, 0.27, 0.23, 1.0],
            (_, true) => ACCENT,
            _ => [0.16, 0.16, 0.17, 0.92],
        };
        c.circle(m, m, m - 1.0, fill, 0.0);
        c.circle(m, m, m - 1.0, HAIRLINE, 1.0);
        let ink = [1.0, 1.0, 1.0, if lit { 1.0 } else { 0.85 }];
        match g {
            Glyph::Close => {
                let d = s * 0.16;
                c.line(m - d, m - d, m + d, m + d, 3.4, ink);
                c.line(m - d, m + d, m + d, m - d, 3.4, ink);
            }
            Glyph::Plus => {
                let d = s * 0.22;
                c.line(m - d, m, m + d, m, 3.6, ink);
                c.line(m, m - d, m, m + d, 3.6, ink);
            }
            Glyph::More => {
                for k in [-1.0f32, 0.0, 1.0] {
                    c.circle(m + k * s * 0.18, m, 3.2, ink, 0.0);
                }
            }
        }
        c.sprite(key)
    })
}

/// Text alone, centred, two lines (an empty display's "Empty" and its hint).
#[allow(dead_code)]
pub fn caption(title: &str, hint: &str) -> Sprite {
    cached_sprite(format!("caption:{title}:{hint}"), |key| {
        let (ts, hs) = (40.0, 22.0);
        let tw = Canvas::text_width(title, ts);
        let hw = Canvas::text_width(hint, hs);
        let w = (tw.max(hw) + 20.0).ceil() as usize;
        let h = (ts + hs * 2.4) as usize;
        let mut c = Canvas::new(w, h);
        c.text(title, ts, (w as f32 - tw) / 2.0, ts, [0.85, 0.85, 0.87, 1.0]);
        c.text(hint, hs, (w as f32 - hw) / 2.0, ts + hs * 1.8, SECONDARY);
        c.sprite(key)
    })
}

/// The cursor where it isn't on a screen: the system's arrow (black, a white edge, its tip the hot
/// spot), `px` sprite pixels for its 24 points.
pub fn arrow(px: f32) -> Sprite {
    // The arrow in its 24-point box, tip at (1, 1).
    const SHAPE: [(f32, f32); 7] = [(1.0, 1.0), (1.0, 18.5), (5.2, 14.6), (8.3, 21.6), (11.2, 20.4), (8.2, 13.6), (13.8, 13.6)];
    let px = (px.round().clamp(12.0, 96.0) / 4.0).round() * 4.0;
    let n = px as usize;
    cached_sprite(format!("arrow:{n}"), |key| {
        let s = px / 24.0;
        let mut c = Canvas::new(n, n);
        let pts: [(f32, f32); 7] = SHAPE.map(|(x, y)| (x * s, y * s));
        let shadow: [(f32, f32); 7] = pts.map(|(x, y)| (x + 0.6 * s, y + 0.9 * s));
        c.polygon(&shadow, [0.0, 0.0, 0.0, 0.25]);
        c.polygon(&pts, [0.0, 0.0, 0.0, 1.0]);
        for i in 0..pts.len() {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            c.line(a.0, a.1, b.0, b.1, 1.4 * s, [1.0, 1.0, 1.0, 1.0]);
        }
        c.sprite(key)
    })
}

/// One line of the right-click menu.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Header(String),
    Choice { label: String, note: String, checked: bool },
    /// "Scale" with − and + either side of the value.
    Stepper { label: String, value: String },
    Action { label: String, destructive: bool },
    Separator,
}

pub const MENU_W: f32 = 360.0;
const ROW_H: f32 = 44.0;
const SEP_H: f32 = 13.0;
const HEADER_H: f32 = 38.0;
const MENU_PAD: f32 = 8.0;
const STEPPER_SPLIT_X: f32 = MENU_W - 100.0; // midpoint of (w - 150) and (w - 50)

/// Where each row is in the painted menu (top, height), for pointing.
pub fn menu_rows(rows: &[Row]) -> Vec<(f32, f32)> {
    let mut y = MENU_PAD;
    rows.iter()
        .map(|r| {
            let h = match r {
                Row::Separator => SEP_H,
                Row::Header(_) => HEADER_H,
                _ => ROW_H,
            };
            let at = (y, h);
            y += h;
            at
        })
        .collect()
}

pub fn menu_height(rows: &[Row]) -> f32 {
    let sum: f32 = rows
        .iter()
        .map(|r| match r {
            Row::Separator => SEP_H,
            Row::Header(_) => HEADER_H,
            _ => ROW_H,
        })
        .sum();
    sum + 2.0 * MENU_PAD
}

/// The menu: dark glass with a hairline, rows; the hovered row in the accent; `hover_x` picks
/// which half of a stepper is lit (− or +).
pub fn menu(rows: &[Row], hover: Option<usize>, hover_x: f32) -> Sprite {
    // Only include stepper side in the key when hovering a Stepper row, matching STEPPER_SPLIT_X exactly.
    let stepper_side: u8 = match hover.and_then(|i| rows.get(i)) {
        Some(Row::Stepper { .. }) => if hover_x < STEPPER_SPLIT_X { 1 } else { 2 },
        _ => 0,
    };
    let key = format!("menu:{rows:?}:{hover:?}:{stepper_side}");
    cached_sprite(key, |key| {
        let layout = menu_rows(rows);
        let h = layout.last().map(|(y, rh)| y + rh + MENU_PAD).unwrap_or(2.0 * MENU_PAD).ceil() as usize;
        let w = MENU_W as usize;
        let mut c = Canvas::new(w, h);
        let bg = Rect { x: 0.5, y: 0.5, w: w as f32 - 1.0, h: h as f32 - 1.0, r: 16.0 };
        c.rounded(bg, [0.13, 0.13, 0.14, 0.94], 0.0);
        c.rounded(bg, HAIRLINE, 1.0);
        let size = 21.0;
        for (i, (r, (y, rh))) in rows.iter().zip(layout).enumerate() {
            let lit = hover == Some(i) && !matches!(r, Row::Header(_) | Row::Separator);
            let base = y + rh / 2.0 + size * 0.36;
            match r {
                Row::Separator => c.rounded(
                    Rect { x: 14.0, y: y + rh / 2.0 - 0.5, w: w as f32 - 28.0, h: 1.0, r: 0.5 },
                    [1.0, 1.0, 1.0, 0.1],
                    0.0,
                ),
                Row::Header(t) => c.text(t, 17.0, 18.0, base, SECONDARY),
                Row::Choice { label, note, checked } => {
                    if lit {
                        c.rounded(Rect { x: 6.0, y, w: w as f32 - 12.0, h: rh, r: 9.0 }, ACCENT, 0.0);
                    }
                    if *checked {
                        c.text("✓", size, 16.0, base, TEXT);
                    }
                    c.text(label, size, 42.0, base, TEXT);
                    let nw = Canvas::text_width(note, 17.0);
                    c.text(note, 17.0, w as f32 - 18.0 - nw, base, if lit { TEXT } else { SECONDARY });
                }
                Row::Stepper { label, value } => {
                    c.text(label, size, 42.0, base, TEXT);
                    let (minus_x, plus_x) = (w as f32 - 150.0, w as f32 - 50.0);
                    for (cx, glyph, side) in [(minus_x, "−", 1u8), (plus_x, "+", 2u8)] {
                        let on = lit && stepper_side == side;
                        c.circle(cx + 14.0, y + rh / 2.0, 15.0, if on { ACCENT } else { [1.0, 1.0, 1.0, 0.1] }, 0.0);
                        c.text(glyph, size, cx + 14.0 - Canvas::text_width(glyph, size) / 2.0, base, TEXT);
                    }
                    let vw = Canvas::text_width(value, size);
                    c.text(value, size, (minus_x + plus_x + 28.0) / 2.0 - vw / 2.0, base, TEXT);
                }
                Row::Action { label, destructive } => {
                    if lit {
                        let fill = if *destructive { [1.0, 0.27, 0.23, 1.0] } else { ACCENT };
                        c.rounded(Rect { x: 6.0, y, w: w as f32 - 12.0, h: rh, r: 9.0 }, fill, 0.0);
                    }
                    let col = if *destructive && !lit { [1.0, 0.42, 0.38, 1.0] } else { TEXT };
                    c.text(label, size, 42.0, base, col);
                }
            }
        }
        c.sprite(key)
    })
}

/// A button of the arrange toolbar: what it does, and its key or gesture under it.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub label: String,
    pub key: String,
    /// A mode that's on (lit).
    pub on: bool,
    /// Off: dimmed, takes no clicks (it needs a screen selected).
    pub enabled: bool,
    pub style: ToolStyle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
pub enum ToolStyle {
    Plain,
    Destructive,
    Primary,
}

const TOOL_H: f32 = 64.0;
const TOOL_GAP: f32 = 6.0;
const BAR_PAD: f32 = 8.0;
const TOOL_LABEL: f32 = 24.0;
const TOOL_KEY: f32 = 17.0;

/// The toolbar's size, and each button's span across it (pixels).
pub fn toolbar_spans(tools: &[Tool]) -> (f32, f32, Vec<(f32, f32)>) {
    let mut x = BAR_PAD;
    let mut spans = Vec::with_capacity(tools.len());
    for t in tools {
        let w = (Canvas::text_width(&t.label, TOOL_LABEL).max(Canvas::text_width(&t.key, TOOL_KEY) + 16.0) + 44.0).max(112.0).ceil();
        spans.push((x, x + w));
        x += w + TOOL_GAP;
    }
    (x - TOOL_GAP + BAR_PAD, TOOL_H + 2.0 * BAR_PAD, spans)
}

/// The button at (x, y) on the toolbar, if any, given precomputed `spans` and height `h`.
pub fn toolbar_hit_spans(h: f32, spans: &[(f32, f32)], x: f32, y: f32) -> Option<usize> {
    if y < BAR_PAD || y > h - BAR_PAD {
        return None;
    }
    spans.iter().position(|(a, b)| x >= *a && x < *b)
}

/// The button at (x, y) on the toolbar, if any.
#[cfg(test)]
pub fn toolbar_hit(tools: &[Tool], x: f32, y: f32) -> Option<usize> {
    let (_, h, spans) = toolbar_spans(tools);
    toolbar_hit_spans(h, &spans, x, y)
}

/// The arrange toolbar: a glass bar of buttons, each its label over its key in a chip.
pub fn toolbar(tools: &[Tool], hover: Option<usize>) -> Sprite {
    cached_sprite(format!("toolbar:{tools:?}:{hover:?}"), |key| {
        let (w, h, spans) = toolbar_spans(tools);
        let mut c = Canvas::new(w.ceil() as usize, h.ceil() as usize);
        let bg = Rect { x: 0.5, y: 0.5, w: w - 1.0, h: h - 1.0, r: 18.0 };
        c.rounded(bg, [0.12, 0.12, 0.13, 0.94], 0.0);
        c.rounded(bg, HAIRLINE, 1.0);
        const RED: [f32; 4] = [1.0, 0.27, 0.23, 1.0];
        for (i, (t, (x0, x1))) in tools.iter().zip(spans).enumerate() {
            let bw = x1 - x0;
            let lit = hover == Some(i) && t.enabled;
            let fill = match (t.style, lit, t.on) {
                (ToolStyle::Destructive, true, _) => RED,
                (_, true, _) | (_, _, true) => ACCENT,
                (ToolStyle::Primary, false, false) => [1.0, 1.0, 1.0, 0.16],
                _ => [1.0, 1.0, 1.0, 0.05],
            };
            c.rounded(Rect { x: x0, y: BAR_PAD, w: bw, h: TOOL_H, r: 12.0 }, fill, 0.0);
            let label = if !t.enabled {
                [1.0, 1.0, 1.0, 0.3]
            } else if t.style == ToolStyle::Destructive && !lit {
                [1.0, 0.42, 0.38, 1.0]
            } else {
                TEXT
            };
            let lw = Canvas::text_width(&t.label, TOOL_LABEL);
            if t.key.is_empty() {
                c.text(&t.label, TOOL_LABEL, x0 + (bw - lw) / 2.0, BAR_PAD + TOOL_H / 2.0 + TOOL_LABEL * 0.35, label);
                continue;
            }
            c.text(&t.label, TOOL_LABEL, x0 + (bw - lw) / 2.0, BAR_PAD + 34.0, label);
            let kw = Canvas::text_width(&t.key, TOOL_KEY);
            let chip = kw + 14.0;
            let on_fill = lit || t.on;
            c.rounded(
                Rect { x: x0 + (bw - chip) / 2.0, y: BAR_PAD + 46.0, w: chip, h: 24.0, r: 6.0 },
                [1.0, 1.0, 1.0, if on_fill { 0.22 } else { 0.08 }],
                0.0,
            );
            let kc = if !t.enabled { [1.0, 1.0, 1.0, 0.25] } else if on_fill { TEXT } else { SECONDARY };
            c.text(&t.key, TOOL_KEY, x0 + (bw - kw) / 2.0, BAR_PAD + 64.0, kc);
        }
        c.sprite(key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paints_premultiplied() {
        let p = pill("Hello", 24.0);
        assert_eq!(p.rgba.len(), (p.w * p.h * 4) as usize);
        // Premultiplied: no channel above alpha.
        assert!(p.rgba.chunks(4).all(|c| c[0] <= c[3] && c[1] <= c[3] && c[2] <= c[3]));
        assert_eq!(p.rgba[3], 0, "the corner outside the pill is clear");
        // Cache returns identical Arc without re-rasterizing.
        let p2 = pill("Hello", 24.0);
        assert!(Arc::ptr_eq(&p.rgba, &p2.rgba));
    }

    #[test]
    fn toolbar_hits_its_buttons() {
        let t = |l: &str| Tool { label: l.into(), key: "K".into(), on: false, enabled: true, style: ToolStyle::Plain };
        let tools = vec![t("One"), t("Two")];
        let (w, h, spans) = toolbar_spans(&tools);
        let bar = toolbar(&tools, Some(1));
        assert_eq!((bar.w, bar.h), (w.ceil() as u32, h.ceil() as u32));
        assert_eq!(toolbar_hit(&tools, (spans[1].0 + spans[1].1) / 2.0, h / 2.0), Some(1));
        assert_eq!(toolbar_hit(&tools, spans[0].1 + 2.0, h / 2.0), None, "the gap");
        assert_eq!(toolbar_hit(&tools, 20.0, 1.0), None, "the padding");
    }

    #[test]
    fn menu_rows_stack() {
        let rows = vec![
            Row::Header("Display".into()),
            Row::Separator,
            Row::Stepper { label: "Scale".into(), value: "100%".into() },
            Row::Action { label: "Take out".into(), destructive: true },
        ];
        let r = menu_rows(&rows);
        assert_eq!(r[1].0, r[0].0 + r[0].1);
        assert!(menu_height(&rows) > r[3].0 + r[3].1);
        let m = menu(&rows, Some(3), 0.0);
        assert_eq!(m.w as f32, MENU_W);
        // Hovering a non-stepper row ignores hover_x changes.
        let m_other_x = menu(&rows, Some(3), 320.0);
        assert!(Arc::ptr_eq(&m.rgba, &m_other_x.rgba));
        // Stepper flips key right at STEPPER_SPLIT_X (260.0).
        let s_left = menu(&rows, Some(2), 255.0);
        let s_right = menu(&rows, Some(2), 265.0);
        assert_ne!(s_left.key, s_right.key);
    }
}
