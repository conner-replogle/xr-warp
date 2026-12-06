//! The glasses' buttons in host render, as the Mac app does it (its docs/research/glasses-buttons.md).
//!
//! In host render the firmware still sees every press but won't act on it (brightness: "invalid scene",
//! recenter: code 4, menu: nothing shown), so we do: brightness keys open our own menu in front of where
//! you look and step the highlighted setting; a main-button click switches between Brightness and
//! Transparency; a long press recenters; a double click does nothing. The menu closes 3 s after the last
//! press. The glasses don't report brightness or tint, so both are remembered here.

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Net log key_type / key_event
pub const KEY_MAIN: u32 = 1;
pub const KEY_UP: u32 = 2;
pub const KEY_DOWN: u32 = 3;
pub const CLICK: u32 = 1;
pub const DOUBLE_CLICK: u32 = 2;
pub const LONG_PRESS: u32 = 3;

pub const BRIGHTNESS_MAX: u32 = 9;
pub const TINT_MAX: u32 = 2; // 0 lightest .. 2 darkest

const OPEN_FOR: Duration = Duration::from_secs(3);
const PANEL_W: usize = 720;
const PANEL_H: usize = 240;
const WIDTH_DEG: f64 = 20.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Row {
    Brightness,
    Transparency,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    SetBrightness(u32),
    SetTint(u32),
    Recenter,
}

/// The menu's picture and where it hangs (degrees; yaw right +, pitch up +).
pub struct Panel {
    pub key: String,
    pub rgba: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub yaw: (f64, f64),
    pub pitch: (f64, f64),
}

pub struct Menu {
    pub brightness: u32,
    pub tint: u32,
    row: Row,
    open_until: Option<Instant>,
    center: (f64, f64),
    font: Option<FontVec>,
    panel: Option<Panel>,
    version: u64,
}

/// The font fontconfig picks for `pattern` ("sans", "sans:bold").
pub fn system_font(pattern: &str) -> Option<FontVec> {
    let out = std::process::Command::new("fc-match").args(["-f", "%{file}", pattern]).output().ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    FontVec::try_from_vec(std::fs::read(path.trim()).ok()?).ok()
}

impl Menu {
    pub fn new(brightness: u32, tint: u32) -> Menu {
        Menu {
            brightness: brightness.min(BRIGHTNESS_MAX),
            tint: tint.min(TINT_MAX),
            row: Row::Brightness,
            open_until: None,
            center: (0.0, 0.0),
            font: system_font("sans:bold"),
            panel: None,
            version: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open_until.is_some_and(|t| Instant::now() < t)
    }

    /// One gesture from the glasses; `gaze` is where the head points (degrees) for placing the menu.
    pub fn key(&mut self, key: u32, event: u32, gaze: (f64, f64)) -> Vec<Action> {
        let mut out = vec![];
        match (key, event) {
            (KEY_MAIN, LONG_PRESS) => out.push(Action::Recenter),
            (KEY_MAIN, CLICK) if self.is_open() => {
                self.row = if self.row == Row::Brightness { Row::Transparency } else { Row::Brightness };
                self.touch();
            }
            (KEY_UP | KEY_DOWN, _) => {
                if !self.is_open() {
                    // The first press only opens the menu, on Brightness, in front of where you look.
                    self.row = Row::Brightness;
                    self.center = gaze;
                } else {
                    let steps = if event == DOUBLE_CLICK { 2 } else { 1 };
                    let up = key == KEY_UP;
                    for _ in 0..steps {
                        match self.row {
                            Row::Brightness => {
                                let b = if up { (self.brightness + 1).min(BRIGHTNESS_MAX) } else { self.brightness.saturating_sub(1) };
                                if b != self.brightness {
                                    self.brightness = b;
                                    out.push(Action::SetBrightness(b));
                                }
                            }
                            // Up means lighter: dimmer level − 1.
                            Row::Transparency => {
                                let t = if up { self.tint.saturating_sub(1) } else { (self.tint + 1).min(TINT_MAX) };
                                if t != self.tint {
                                    self.tint = t;
                                    out.push(Action::SetTint(t));
                                }
                            }
                        }
                    }
                }
                self.touch();
            }
            _ => {}
        }
        out
    }

    fn touch(&mut self) {
        self.open_until = Some(Instant::now() + OPEN_FOR);
        self.version += 1;
        self.panel = None;
    }

    /// The panel to draw while the menu is open.
    pub fn panel(&mut self) -> Option<&Panel> {
        if !self.is_open() {
            self.open_until = None;
            return None;
        }
        if self.panel.is_none() {
            let rgba = self.paint();
            let half_w = WIDTH_DEG / 2.0;
            let half_h = WIDTH_DEG * PANEL_H as f64 / PANEL_W as f64 / 2.0;
            self.panel = Some(Panel {
                key: format!("glasses-menu:{}", self.version),
                rgba: Arc::new(rgba),
                width: PANEL_W as u32,
                height: PANEL_H as u32,
                yaw: (self.center.0 - half_w, self.center.0 + half_w),
                pitch: (self.center.1 - half_h, self.center.1 + half_h),
            });
        }
        self.panel.as_ref()
    }

    fn paint(&self) -> Vec<u8> {
        let mut img = Img { px: vec![0; PANEL_W * PANEL_H * 4], w: PANEL_W, h: PANEL_H };
        img.rect(0, 0, PANEL_W, PANEL_H, [28, 30, 36]);
        img.border(0, 0, PANEL_W, PANEL_H, 3, [90, 96, 110]);
        let rows = [
            (Row::Brightness, "Brightness", self.brightness + 1, BRIGHTNESS_MAX + 1),
            (Row::Transparency, "Transparency", TINT_MAX + 1 - self.tint, TINT_MAX + 1),
        ];
        for (i, (row, label, filled, total)) in rows.into_iter().enumerate() {
            let top = 20 + i * 104;
            let selected = row == self.row;
            if selected {
                img.rect(12, top, PANEL_W - 24, 96, [52, 58, 72]);
            }
            let text_color = if selected { [255, 255, 255] } else { [150, 155, 165] };
            if let Some(f) = &self.font {
                img.text(f, label, 36.0, 34.0, top as f32 + 61.0, text_color);
            }
            // The level as segments.
            let (x0, x1) = (330usize, PANEL_W - 36);
            let gap = 8;
            let seg = (x1 - x0 - gap * (total as usize - 1)) / total as usize;
            for s in 0..total as usize {
                let x = x0 + s * (seg + gap);
                let on = (s as u32) < filled;
                let c = match (on, selected) {
                    (true, true) => [110, 190, 255],
                    (true, false) => [120, 130, 145],
                    (false, _) => [58, 62, 72],
                };
                img.rect(x, top + 30, seg, 36, c);
            }
        }
        img.px
    }
}

struct Img {
    px: Vec<u8>,
    w: usize,
    h: usize,
}

impl Img {
    fn rect(&mut self, x: usize, y: usize, w: usize, h: usize, c: [u8; 3]) {
        for yy in y..(y + h).min(self.h) {
            for xx in x..(x + w).min(self.w) {
                let i = (yy * self.w + xx) * 4;
                self.px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
    }
    fn border(&mut self, x: usize, y: usize, w: usize, h: usize, t: usize, c: [u8; 3]) {
        self.rect(x, y, w, t, c);
        self.rect(x, y + h - t, w, t, c);
        self.rect(x, y, t, h, c);
        self.rect(x + w - t, y, t, h, c);
    }
    fn text(&mut self, font: &FontVec, s: &str, size: f32, x: f32, baseline: f32, c: [u8; 3]) {
        let scale = PxScale::from(size);
        let sf = font.as_scaled(scale);
        let mut cx = x;
        for ch in s.chars() {
            let id = font.glyph_id(ch);
            if let Some(o) = font.outline_glyph(id.with_scale_and_position(scale, point(cx, baseline))) {
                let b = o.px_bounds();
                o.draw(|gx, gy, cov| {
                    let (px, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
                    if px < 0 || py < 0 || px as usize >= self.w || py as usize >= self.h {
                        return;
                    }
                    let i = (py as usize * self.w + px as usize) * 4;
                    for k in 0..3 {
                        let bg = self.px[i + k] as f32;
                        self.px[i + k] = (bg + (c[k] as f32 - bg) * cov.clamp(0.0, 1.0)) as u8;
                    }
                });
            }
            cx += sf.h_advance(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_brightness_press_only_opens() {
        let mut m = Menu::new(6, 1);
        assert!(m.key(KEY_UP, CLICK, (0.0, 0.0)).is_empty());
        assert!(m.is_open());
        assert_eq!(m.key(KEY_UP, CLICK, (0.0, 0.0)), vec![Action::SetBrightness(7)]);
        assert_eq!(m.key(KEY_DOWN, CLICK, (0.0, 0.0)), vec![Action::SetBrightness(6)]);
    }

    #[test]
    fn main_click_switches_row_and_up_is_lighter() {
        let mut m = Menu::new(6, 1);
        m.key(KEY_DOWN, CLICK, (0.0, 0.0));
        assert!(m.key(KEY_MAIN, CLICK, (0.0, 0.0)).is_empty());
        assert_eq!(m.key(KEY_UP, CLICK, (0.0, 0.0)), vec![Action::SetTint(0)]);
        assert!(m.key(KEY_UP, CLICK, (0.0, 0.0)).is_empty()); // already lightest
        assert_eq!(m.key(KEY_DOWN, DOUBLE_CLICK, (0.0, 0.0)), vec![Action::SetTint(1), Action::SetTint(2)]);
    }

    #[test]
    fn limits_and_other_buttons() {
        let mut m = Menu::new(9, 0);
        m.key(KEY_UP, CLICK, (0.0, 0.0));
        assert!(m.key(KEY_UP, CLICK, (0.0, 0.0)).is_empty()); // already brightest
        assert_eq!(m.key(KEY_MAIN, LONG_PRESS, (0.0, 0.0)), vec![Action::Recenter]);
        assert!(m.key(KEY_MAIN, DOUBLE_CLICK, (0.0, 0.0)).is_empty());
        let mut closed = Menu::new(5, 1);
        assert!(closed.key(KEY_MAIN, CLICK, (0.0, 0.0)).is_empty()); // a click with the menu closed: nothing
        assert!(!closed.is_open());
    }

    #[test]
    fn panel_is_drawn_where_you_looked() {
        let mut m = Menu::new(6, 1);
        m.key(KEY_UP, CLICK, (30.0, -5.0));
        let p = m.panel().unwrap();
        assert_eq!(p.rgba.len(), (p.width * p.height * 4) as usize);
        assert!(((p.yaw.0 + p.yaw.1) / 2.0 - 30.0).abs() < 1e-9);
        assert!(((p.pitch.0 + p.pitch.1) / 2.0 + 5.0).abs() < 1e-9);
    }
}
