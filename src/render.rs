//! 1-bit screen renderer. Output is already pure black/white so the SDK's quantizer/dither
//! has nothing left to change.
//!
//! The device panel is 400x300 with its keys on the right. It can stand four ways (see
//! `config::Rotation`): the screen is drawn upright for the chosen way (landscape 400x300 or
//! portrait 300x400, each with its own layout) and turned to the panel only when pushed.
use crate::state::{DeviceInfo, PermPrompt, Phase, Session, State, Voice, VoiceStage, Window};
use crate::transcript;
use chrono::{DateTime, Datelike, Local};
use crate::bdf::{Bdf, Glyph};
use fontdue::{Font, FontSettings};

/// The panel, as the device takes frames.
pub const W: i32 = 400;
pub const H: i32 = 300;
/// Coverage threshold (0-255) for turning anti-aliased glyphs into 1-bit pixels.
const INK: u8 = 100;

/// What a piece of text is, independent of which font draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    Title,
    Body,
    Label,
    Number,
    /// The big quota-used number: Terminus 24 pixel-doubled.
    Hero,
    /// The status headline: the 12px pixel font pixel-doubled, so CJK stays crisp at 24px.
    Head,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    /// Hand-drawn bitmap fonts: Terminus Bold for Latin titles/numbers, Fusion Pixel 12px for the rest.
    Bitmap,
    /// Microsoft YaHei everywhere (anti-aliased outlines thresholded to 1 bit) - for comparison.
    System,
}

impl Theme {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bitmap" => Some(Theme::Bitmap),
            "system" => Some(Theme::System),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Set {
    Regular,
    Bold,
    Pixel,
    Ter20,
    Ter24,
}

#[derive(Clone, Copy)]
struct Spec {
    set: Set,
    px: f32,
    embolden: bool,
    /// Whole-pixel magnification (bitmap faces only look right at integer scales).
    scale: i32,
}

/// Where one character is drawn from.
enum Src<'a> {
    Ttf(&'a Font, f32),
    Bdf(&'a Glyph),
}

const PIXEL_FONT: &[u8] = include_bytes!("../assets/fonts/fusion-pixel-12px-proportional-zh_hans.ttf");

pub struct Fonts {
    regular: Vec<Font>,
    bold: Vec<Font>,
    pixel: Vec<Font>,
    ter20: Bdf,
    ter24: Bdf,
    pub theme: Theme,
}

fn load(paths: &[&str]) -> Vec<Font> {
    paths
        .iter()
        .filter_map(|p| {
            let bytes = std::fs::read(p).ok()?;
            Font::from_bytes(bytes, FontSettings { collection_index: 0, scale: 40.0, ..Default::default() }).ok()
        })
        .collect()
}

impl Fonts {
    pub fn load_system(theme: Theme) -> Result<Self, String> {
        let f = |n: &str| format!("C:/Windows/Fonts/{n}");
        let regular = load(&[&f("msyh.ttc"), &f("BIZ-UDGothicR.ttc"), &f("segoeui.ttf")]);
        let bold = load(&[&f("msyhbd.ttc"), &f("BIZ-UDGothicB.ttc"), &f("segoeuib.ttf")]);
        if regular.is_empty() || bold.is_empty() {
            return Err("找不到可用字体（需要 C:/Windows/Fonts/msyh.ttc 等）".into());
        }
        let pixel = vec![
            Font::from_bytes(PIXEL_FONT, FontSettings { collection_index: 0, scale: 12.0, ..Default::default() })
                .map_err(|e| e.to_string())?,
        ];
        Ok(Self {
            regular,
            bold,
            pixel,
            ter20: Bdf::parse(include_str!("../assets/fonts/ter-u20b.bdf"))?,
            ter24: Bdf::parse(include_str!("../assets/fonts/ter-u24b.bdf"))?,
            theme,
        })
    }

    fn spec(&self, face: Face) -> Spec {
        let sp = |set, px, embolden| Spec { set, px, embolden, scale: 1 };
        let x2 = |set, px| Spec { set, px, embolden: false, scale: 2 };
        use Face::*;
        use Set::*;
        match (self.theme, face) {
            (Theme::Bitmap, Title) => sp(Ter20, 20.0, false),
            (Theme::Bitmap, Body) => sp(Pixel, 12.0, false),
            (Theme::Bitmap, Label) => sp(Pixel, 12.0, true),
            (Theme::Bitmap, Number) => sp(Ter24, 24.0, false),
            (Theme::Bitmap, Hero) => x2(Ter24, 24.0),
            (Theme::Bitmap, Head) => x2(Pixel, 12.0),
            (Theme::System, Title) => sp(Bold, 17.0, false),
            (Theme::System, Body) => sp(Regular, 13.0, false),
            (Theme::System, Label) => sp(Bold, 15.0, false),
            (Theme::System, Number) => sp(Bold, 19.0, false),
            (Theme::System, Hero) => sp(Bold, 46.0, false),
            (Theme::System, Head) => sp(Bold, 22.0, false),
        }
    }

    fn ttf(&self, set: Set) -> &[Font] {
        match set {
            Set::Regular => &self.regular,
            Set::Pixel => &self.pixel,
            _ => &self.bold,
        }
    }
    fn bdf(&self, set: Set) -> Option<&Bdf> {
        match set {
            Set::Ter20 => Some(&self.ter20),
            Set::Ter24 => Some(&self.ter24),
            _ => None,
        }
    }

    /// Glyph source for one char. Bitmap sets fall back to the pixel font (CJK in titles),
    /// then to the system font.
    fn pick(&self, sp: Spec, c: char) -> Src<'_> {
        if let Some(b) = self.bdf(sp.set) {
            if let Some(g) = b.glyph(c) {
                return Src::Bdf(g);
            }
            return self.pick(Spec { set: Set::Pixel, px: 12.0, ..sp }, c);
        }
        let set = self.ttf(sp.set);
        if let Some(f) = set.iter().find(|f| f.lookup_glyph_index(c) != 0) {
            return Src::Ttf(f, sp.px);
        }
        let f = self.regular.iter().find(|f| f.lookup_glyph_index(c) != 0).unwrap_or(&self.regular[0]);
        Src::Ttf(f, sp.px.max(13.0))
    }

    fn advance(src: &Src, c: char) -> i32 {
        match src {
            Src::Ttf(f, px) => f.metrics(c, *px).advance_width.round() as i32,
            Src::Bdf(g) => g.dwidth,
        }
    }

    pub fn width(&self, face: Face, text: &str) -> i32 {
        let sp = self.spec(face);
        text.chars().map(|c| Self::advance(&self.pick(sp, c), c) * sp.scale).sum::<i32>() + sp.embolden as i32
    }

    /// Height of a line of this face in screen pixels.
    pub fn height(&self, face: Face) -> i32 {
        let sp = self.spec(face);
        sp.scale
            * match self.bdf(sp.set) {
                Some(b) => b.ascent + b.descent,
                // The font's own line box; the nominal size is smaller than ascent + descent,
                // which put text a few pixels low when centring.
                None => self.ttf(sp.set)[0]
                    .horizontal_line_metrics(sp.px)
                    .map(|m| (m.ascent - m.descent).round() as i32)
                    .unwrap_or(sp.px as i32),
            }
    }

    fn ascent(&self, sp: Spec) -> i32 {
        if let Some(b) = self.bdf(sp.set) {
            return b.ascent * sp.scale;
        }
        let m = self.ttf(sp.set)[0].horizontal_line_metrics(sp.px);
        sp.scale * m.map(|m| m.ascent.round() as i32).unwrap_or((sp.px * 0.9) as i32)
    }

    /// Cut text to max width, adding an ellipsis.
    pub fn fit(&self, face: Face, text: &str, max: i32) -> String {
        if self.width(face, text) <= max {
            return text.to_string();
        }
        let ell = self.width(face, "…");
        let mut out = String::new();
        let mut w = 0;
        for c in text.chars() {
            let cw = self.width(face, &c.to_string());
            if w + cw + ell > max {
                break;
            }
            out.push(c);
            w += cw;
        }
        out + "…"
    }
}

#[derive(Clone)]
pub struct Canvas {
    pub w: i32,
    pub h: i32,
    px: Vec<bool>, // true = black
}

impl Canvas {
    /// Upright drawing surface: landscape 400x300, or portrait 300x400.
    pub fn new(portrait: bool) -> Self {
        let (w, h) = if portrait { (H, W) } else { (W, H) };
        Self { w, h, px: vec![false; (w * h) as usize] }
    }
    pub fn portrait(&self) -> bool {
        self.h > self.w
    }
    /// Middle of the footer line.
    fn foot(&self) -> i32 {
        self.h - 14
    }
    /// Conversation lines per page.
    pub fn conv_lines(&self) -> usize {
        ((self.foot() - 11 - CONV_TOP) / CONV_LINE_H) as usize
    }
    /// Key names in a hint. Standing portrait, the keys sit along the top or bottom edge, so
    /// the device's up/down keys read as left/right.
    fn keys(&self, hint: &str) -> String {
        if self.portrait() { hint.replace('上', "左").replace('下', "右") } else { hint.to_string() }
    }
    /// This upright picture as the panel shows it, the device standing `rot` (see
    /// `config::Rotation`): 0 as is, 180 upside down, 90 turned so the keys are on top
    /// (the picture turns clockwise onto the panel), 270 with the keys at the bottom.
    pub fn to_panel(&self, rot: u16) -> Canvas {
        let mut out = Canvas::new(false);
        for y in 0..H {
            for x in 0..W {
                let (sx, sy) = match rot {
                    180 => (W - 1 - x, H - 1 - y),
                    90 => (y, W - 1 - x),
                    270 => (H - 1 - y, x),
                    _ => (x, y),
                };
                out.px[(y * W + x) as usize] = self.get(sx, sy);
            }
        }
        out
    }
    fn get(&self, x: i32, y: i32) -> bool {
        (0..self.w).contains(&x) && (0..self.h).contains(&y) && self.px[(y * self.w + x) as usize]
    }
    pub fn set(&mut self, x: i32, y: i32, black: bool) {
        if (0..self.w).contains(&x) && (0..self.h).contains(&y) {
            self.px[(y * self.w + x) as usize] = black;
        }
    }
    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, black: bool) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.set(xx, yy, black);
            }
        }
    }
    pub fn outline(&mut self, x: i32, y: i32, w: i32, h: i32, t: i32, black: bool) {
        self.fill(x, y, w, t, black);
        self.fill(x, y + h - t, w, t, black);
        self.fill(x, y, t, h, black);
        self.fill(x + w - t, y, t, h, black);
    }
    /// Draw text with its top at `top`. Returns the advance width.
    pub fn text(&mut self, f: &Fonts, x: i32, top: i32, face: Face, s: &str, black: bool) -> i32 {
        let sp = f.spec(face);
        let base = top + f.ascent(sp);
        let bold = sp.embolden as i32;
        let k = sp.scale;
        let mut pen = x;
        for c in s.chars() {
            let src = f.pick(sp, c);
            match &src {
                Src::Bdf(g) => {
                    let gy = base - (g.yoff + g.h) * k;
                    for yy in 0..g.h {
                        for xx in 0..g.w {
                            if g.on(xx, yy) {
                                self.fill(pen + (g.xoff + xx) * k, gy + yy * k, k + bold, k, black);
                            }
                        }
                    }
                }
                Src::Ttf(font, px) => {
                    let (m, bmp) = font.rasterize(c, *px);
                    let gx = pen + m.xmin * k;
                    let gy = base - (m.height as i32 + m.ymin) * k;
                    for yy in 0..m.height {
                        for xx in 0..m.width {
                            if bmp[yy * m.width + xx] >= INK {
                                self.fill(gx + xx as i32 * k, gy + yy as i32 * k, k + bold, k, black);
                            }
                        }
                    }
                }
            }
            pen += Fonts::advance(&src, c) * k;
        }
        pen - x
    }
    pub fn text_right(&mut self, f: &Fonts, right: i32, top: i32, face: Face, s: &str, black: bool) {
        let w = f.width(face, s);
        self.text(f, right - w, top, face, s, black);
    }
    pub fn text_center(&mut self, f: &Fonts, cx: i32, top: i32, face: Face, s: &str, black: bool) {
        let w = f.width(face, s);
        self.text(f, cx - w / 2, top, face, s, black);
    }

    /// 8-bit grayscale PNG (0 / 255 only).
    pub fn to_png(&self) -> Vec<u8> {
        let gray: Vec<u8> = self.px.iter().map(|&b| if b { 0 } else { 255 }).collect();
        let img = image::GrayImage::from_raw(self.w as u32, self.h as u32, gray).expect("size");
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).expect("png");
        out.into_inner()
    }
}

fn elapsed(since: DateTime<Local>, now: DateTime<Local>) -> String {
    let m = (now - since).num_minutes().max(0);
    if m < 1 {
        "<1分".into()
    } else if m < 60 {
        format!("{m}分")
    } else {
        format!("{}时{:02}分", m / 60, m % 60)
    }
}

/// Left column holding quota and clock, drawn white-on-black.
const SPINE: i32 = 128;
/// Left edge of the session panel.
const PANEL: i32 = SPINE + 10;

fn weekday(t: DateTime<Local>) -> &'static str {
    ["一", "二", "三", "四", "五", "六", "日"][t.weekday().num_days_from_monday() as usize]
}

/// When the window refills: a countdown for the 5-hour window, a day and time for the weekly one.
fn reset_label(w: &Window, now: DateTime<Local>, countdown: bool) -> String {
    let Some(t) = w.resets_at else { return String::new() };
    let m = (t - now).num_minutes().max(0);
    if countdown && m < 24 * 60 {
        return if m < 60 { format!("{m}分后重置") } else { format!("{}时{:02}分后重置", m / 60, m % 60) };
    }
    if t.date_naive() == now.date_naive() {
        t.format("今天 %H:%M 重置").to_string()
    } else {
        format!("周{} {} 重置", weekday(t), t.format("%H:%M"))
    }
}

/// Top coordinate that vertically centres `face` on the line `mid`.
fn mid(f: &Fonts, face: Face, mid: i32) -> i32 {
    mid - f.height(face) / 2
}

/// Ten white cells on the black spine; lit cells = quota used (same direction as Claude's own usage bars).
fn gauge(c: &mut Canvas, x: i32, y: i32, used: f64) {
    let lit = if used <= 0.0 { 0 } else { ((used / 10.0).round() as i32).clamp(1, 10) };
    for i in 0..10 {
        let cx = x + i * 11;
        if i < lit {
            c.fill(cx, y, 9, 9, false);
        } else {
            c.outline(cx, y, 9, 9, 1, false);
        }
    }
}

/// Wi-Fi fan, 13×9: arcs from the outside in, then the point. An arc above the signal level
/// is drawn dotted, so a weak signal still reads as Wi-Fi.
const WIFI: [&str; 9] = [
    "...3333333...",
    ".33.......33.",
    "3...22222...3",
    "..22.....22..",
    ".....111.....",
    "....1...1....",
    ".............",
    ".....000.....",
    "......0......",
];
const BOLT: [&str; 7] = ["...##", "..##.", ".##..", "#####", "..##.", ".##..", "##..."];
/// Height of the status icons.
const ICON_H: i32 = 9;

/// Arcs lit for a signal strength: about what phones show.
fn wifi_level(rssi: i8) -> u8 {
    match rssi {
        r if r >= -60 => 3,
        r if r >= -70 => 2,
        r if r >= -80 => 1,
        _ => 0,
    }
}

fn bitmap(c: &mut Canvas, x: i32, y: i32, rows: &[&str], ink: bool, lit: impl Fn(char) -> Option<bool>) {
    for (dy, row) in rows.iter().enumerate() {
        for (dx, ch) in row.chars().enumerate() {
            let (px, py) = (x + dx as i32, y + dy as i32);
            match lit(ch) {
                Some(true) => c.set(px, py, ink),
                Some(false) if (px + py) % 2 == 0 => c.set(px, py, ink),
                _ => {}
            }
        }
    }
}

/// The device's Wi-Fi, battery level and charging, right-aligned at `right`, icons from `top`.
/// Like a phone's status bar: ⌔  87% ⚡▭. Returns the left edge.
fn device_status(c: &mut Canvas, f: &Fonts, right: i32, top: i32, ink: bool, d: &DeviceInfo) -> i32 {
    // Battery: 16×9 body and a 2×5 terminal; the inside fills 12 px wide.
    let bx = right - 18;
    c.outline(bx, top, 16, ICON_H, 1, ink);
    c.fill(bx + 16, top + 2, 2, 5, ink);
    if let Some(p) = d.battery {
        let w = ((p.min(100) as i32 * 12 + 99) / 100).clamp(if p > 0 { 1 } else { 0 }, 12);
        c.fill(bx + 2, top + 2, w, 5, ink);
    }
    let mut x = bx;
    if d.charging == Some(true) {
        x -= 7;
        bitmap(c, x, top + 1, &BOLT, ink, |ch| (ch == '#').then_some(true));
    }
    if let Some(p) = d.battery {
        let s = format!("{p}%");
        x -= f.width(Face::Body, &s) + 3;
        c.text(f, x, mid(f, Face::Body, top + ICON_H / 2), Face::Body, &s, ink);
    }
    if let Some(r) = d.rssi {
        let level = wifi_level(r);
        x -= 13 + 7;
        bitmap(c, x, top, &WIFI, ink, |ch| ch.to_digit(10).map(|n| n == 0 || n as u8 <= level));
    }
    x
}

/// One quota window on the spine. `hero` draws the number pixel-doubled.
///
/// Label and number share one line, the number right-aligned. Big, the label stands as two
/// short lines beside it, its top level with the digits' (5小时 / 已用  37%); when big doesn't
/// fit (100%), and for the other window, both are normal size, centred on one line (7天已用 62%).
fn quota_block(c: &mut Canvas, f: &Fonts, x: i32, y: i32, label: &str, w: Option<Window>, hero: bool, now: DateTime<Local>) -> i32 {
    let right = SPINE - 10;
    let used = w.map(|w| w.used_pct.clamp(0.0, 100.0));
    let num = used.map_or("--".to_string(), |u| format!("{u:.0}"));
    let pct_w = if used.is_some() { 2 + f.width(Face::Number, "%") } else { 0 };
    let span = |face| f.width(face, &num) + pct_w;
    let stack_w = f.width(Face::Label, label).max(f.width(Face::Label, "已用"));
    let big = hero && stack_w + 8 + span(Face::Hero) <= right - x;
    let face = if big { Face::Hero } else { Face::Number };
    let h = f.height(face);
    let nx = right - span(face);
    let nw = c.text(f, nx, y, face, &num, false);
    let drop = if big { 4 } else { 0 };
    if used.is_some() {
        c.text(f, nx + nw + 2, y + h - f.height(Face::Number) - drop, Face::Number, "%", false);
    }
    if big {
        // Digits sit 7 px below the top of the big line box.
        c.text(f, x, y + 7, Face::Label, label, false);
        c.text(f, x, y + 7 + f.height(Face::Label), Face::Label, "已用", false);
    } else {
        c.text(f, x, mid(f, Face::Label, y + h / 2), Face::Label, &format!("{label}已用"), false);
    }
    let gy = y + h + 2;
    let Some(w) = w else {
        c.text(f, x, gy, Face::Body, "等待用量数据", false);
        return gy + 14;
    };
    gauge(c, x, gy, used.unwrap_or(0.0));
    c.text(f, x, gy + 14, Face::Body, &reset_label(&w, now, hero), false);
    gy + 28
}

/// Landscape: the black spine on the left. Like the portrait masthead, one job per layer:
///
///   ⌔ 87% ⚡▭      the device, a quiet strip on top
///   5小时   37%    the readings
///   已用
///   ■■■■□□□□□□
///   2时13分后重置
///   ···········
///   7天已用  62%
///   ■■■■■■□□□□
///   周一 16:09 重置
///                  (room)
///   Max 5x         who and when, anchored to the bottom
///   someone
///   16:10
///   12月10日 周四
fn spine(c: &mut Canvas, f: &Fonts, st: &State, now: DateTime<Local>) {
    c.fill(0, 0, SPINE, c.h, true);
    let top = match &st.device {
        Some(d) => {
            device_status(c, f, SPINE - 10, 6, false, d);
            22
        }
        None => 10,
    };
    let u = &st.usage;
    if u.five_hour.is_some() || u.updated.is_none() {
        let y = quota_block(c, f, 10, top, "5小时", u.five_hour, true, now);
        dotted(c, 10, SPINE - 10, y + 4, false);
        quota_block(c, f, 10, y + 14, "7天", u.seven_day, false, now);
    } else {
        // Usage arrived without a 5-hour window: the plan (Ultra) has none, so the week is the
        // headline, and the plan name below says why.
        quota_block(c, f, 10, top, "7天", u.seven_day, true, now);
    }

    // Bottom: plan and account, then the clock and date.
    let clock_top = c.h - 54;
    if let Some(a) = &st.account {
        let max = SPINE - 20;
        let email = if f.width(Face::Body, &a.email) <= max {
            a.email.clone()
        } else {
            f.fit(Face::Body, a.email.split('@').next().unwrap_or(&a.email), max)
        };
        c.text(f, 10, clock_top - 38, Face::Label, &a.plan, false);
        c.text(f, 10, clock_top - 22, Face::Body, &email, false);
    }
    c.text(f, 10, clock_top, Face::Number, &now.format("%H:%M").to_string(), false);
    let date = format!("{}月{}日 周{}", now.month(), now.day(), weekday(now));
    c.text(f, 10, c.h - 24, Face::Body, &date, false);
}

/// Portrait: what the spine holds, as a masthead across the top. Returns its height.
/// Three layers, like an e-reader's top bar over the page: a quiet status strip, the two
/// readings, then the gauge.
///
///   12月10日 周四                  ⌔ 87% ⚡▭    date and the device, small
///   5小时已用 37%                      16:10    the headline window and the clock, on one baseline
///   ■■■■□□□□□□ 2时13分后重置         Max 5x    the gauge on the plan's line
///   ·······························
///   7天 62% ■■■■■■□□□□  周日 16:09 重置        the other window on one line
fn top_band(c: &mut Canvas, f: &Fonts, st: &State, now: DateTime<Local>) -> i32 {
    let (l, r) = (10, c.w - 10);
    let body_h = f.height(Face::Body);
    let strip = 4; // top of the status strip's text
    let hero_top = strip + body_h + 2;
    // Digits sit this far below the top of their line box; the label lines up with them.
    let digits = 7;
    let gy = hero_top + f.height(Face::Hero) + 2;
    let line = gy + 16;
    let row = line + 16;
    // Plans without a 5-hour window (Ultra) have only the week: the band ends under its gauge.
    let u = &st.usage;
    let has_five = u.five_hour.is_some() || u.updated.is_none();
    let band = if has_five { row + 20 } else { gy + 20 };
    c.fill(0, 0, c.w, band, true);

    // Status strip: the date, and the device's Wi-Fi and battery.
    let date = format!("{}月{}日 周{}", now.month(), now.day(), weekday(now));
    c.text(f, l, strip, Face::Body, &date, false);
    if let Some(d) = &st.device {
        device_status(c, f, r, strip + body_h / 2 - ICON_H / 2, false, d);
    }

    // The readings: the headline window on the left, the clock on the right, one baseline.
    // Without a 5-hour window the week is the headline.
    let (label, main) = if has_five { ("5小时", u.five_hour) } else { ("7天", u.seven_day) };
    let label = format!("{label}已用");
    c.text(f, l, hero_top + digits, Face::Label, &label, false);
    let nx = l + f.width(Face::Label, &label) + 8;
    let num = main.map_or("--".to_string(), |w| format!("{:.0}", w.used_pct.clamp(0.0, 100.0)));
    let nw = c.text(f, nx, hero_top, Face::Hero, &num, false);
    let small_top = hero_top + f.height(Face::Hero) - f.height(Face::Number) - 4;
    if main.is_some() {
        c.text(f, nx + nw + 2, small_top, Face::Number, "%", false);
    }
    c.text_right(f, r, small_top, Face::Number, &now.format("%H:%M").to_string(), false);

    // The gauge, with the plan at the end of its line.
    if let Some(a) = &st.account {
        c.text_right(f, r, mid(f, Face::Label, gy + 4), Face::Label, &a.plan, false);
    }
    match main {
        Some(w) => {
            gauge(c, l, gy, w.used_pct.clamp(0.0, 100.0));
            c.text(f, l + 118, mid(f, Face::Body, gy + 4), Face::Body, &reset_label(&w, now, has_five), false);
        }
        None => {
            c.text(f, l, mid(f, Face::Body, gy + 4), Face::Body, "等待用量数据", false);
        }
    }

    // One line below: the week (or why there is no 5-hour window).
    if !has_five {
        return band;
    }
    dotted(c, l, r, line, false);
    c.text(f, l, mid(f, Face::Label, row), Face::Label, "7天", false);
    let x = l + f.width(Face::Label, "7天") + 6;
    match u.seven_day {
        Some(w) => {
            let used = w.used_pct.clamp(0.0, 100.0);
            let nw = c.text(f, x, mid(f, Face::Number, row), Face::Number, &format!("{used:.0}%"), false);
            let gx = x + nw + 8;
            gauge(c, gx, row - 4, used);
            // The reset time right-aligned; drop the word 重置 if it would touch the gauge.
            let full = reset_label(&w, now, false);
            let short = full.trim_end_matches(" 重置").to_string();
            let text = if r - f.width(Face::Body, &full) >= gx + 110 + 6 { full } else { short };
            c.text_right(f, r, mid(f, Face::Body, row), Face::Body, &text, false);
        }
        None => {
            c.text(f, x, mid(f, Face::Body, row), Face::Body, "等待用量数据", false);
        }
    }
    band
}

fn dotted(c: &mut Canvas, x0: i32, x1: i32, y: i32, black: bool) {
    for x in (x0..x1).step_by(3) {
        c.set(x, y, black);
    }
}

/// Two-character status stamp. Fill weight encodes urgency: solid when the session is waiting
/// on you, outlined while it works, bare text once it is done or idle.
fn stamp(c: &mut Canvas, f: &Fonts, x: i32, cy: i32, phase: Phase, fg: bool) {
    let word = match phase {
        Phase::NeedsPermission => "批准",
        Phase::WaitingInput => "输入",
        Phase::Working => "运行",
        Phase::Done => "完成",
        Phase::Idle => "空闲",
    };
    let (w, h) = (34, 18);
    let y = cy - h / 2;
    match phase {
        Phase::NeedsPermission | Phase::WaitingInput => {
            c.fill(x, y, w, h, fg);
            c.text_center(f, x + w / 2, mid(f, Face::Label, cy), Face::Label, word, !fg);
        }
        Phase::Working => {
            c.outline(x, y, w, h, 1, fg);
            c.text_center(f, x + w / 2, mid(f, Face::Label, cy), Face::Label, word, fg);
        }
        _ => c.text_center(f, x + w / 2, mid(f, Face::Body, cy), Face::Body, word, fg),
    }
}

fn session_row(c: &mut Canvas, f: &Fonts, left: i32, y: i32, h: i32, s: &Session, name: &str, selected: bool, now: DateTime<Local>) {
    // The selected row is inverted; everything inside swaps ink.
    let fg = !selected;
    if selected {
        c.fill(left - 6, y, c.w - left + 6, h - 1, true);
    }
    let (l1, l2) = (y + h / 2 - 8, y + h / 2 + 10);
    stamp(c, f, left, l1, s.phase, fg);
    let tx = left + 42;
    let el = elapsed(s.since, now);
    let el_w = f.width(Face::Body, &el);
    c.text_right(f, c.w - 8, mid(f, Face::Body, l1), Face::Body, &el, fg);
    let name = f.fit(Face::Title, name, c.w - 8 - el_w - 8 - tx);
    c.text(f, tx, mid(f, Face::Title, l1), Face::Title, &name, fg);
    // Second line: what the session is about. The tool name only matters when it needs approval.
    let detail = match (s.phase, &s.tool, &s.title) {
        (Phase::NeedsPermission, Some(t), _) => format!("{t} 需要批准"),
        (_, _, Some(title)) => title.clone(),
        (Phase::NeedsPermission, ..) => "等你批准".into(),
        (Phase::WaitingInput, ..) => "等你回复".into(),
        _ => String::new(),
    };
    let detail = f.fit(Face::Body, &detail, c.w - 8 - tx);
    c.text(f, tx, mid(f, Face::Body, l2), Face::Body, &detail, fg);
}

/// The one sentence that answers "do I need to look?".
fn headline(sessions: &[&Session]) -> String {
    let count = |p: &[Phase]| sessions.iter().filter(|s| p.contains(&s.phase)).count();
    let waiting = count(&[Phase::NeedsPermission, Phase::WaitingInput]);
    let working = count(&[Phase::Working]);
    if sessions.is_empty() {
        "没有会话".into()
    } else if waiting > 0 {
        format!("{waiting} 个在等你")
    } else if working > 0 {
        format!("{working} 个在运行")
    } else if count(&[Phase::Done]) > 0 {
        "都做完了".into()
    } else {
        "都空闲".into()
    }
}

/// Project names, numbered when several sessions share one.
fn display_names(sessions: &[&Session]) -> Vec<String> {
    // Numbered by session id, not list position, so "#2" stays "#2" as the list reorders.
    sessions
        .iter()
        .map(|s| {
            let p = s.project();
            let same: Vec<&str> = sessions.iter().filter(|o| o.project() == p).map(|o| o.id.as_str()).collect();
            if same.len() < 2 {
                return p;
            }
            let i = 1 + same.iter().filter(|id| **id < s.id.as_str()).count();
            format!("{p} #{i}")
        })
        .collect()
}

/// Break text into lines no wider than `max` pixels (CJK-friendly: breaks between any chars).
fn wrap(f: &Fonts, face: Face, text: &str, max: i32) -> Vec<String> {
    let mut out = Vec::new();
    let width = |s: &str| s.chars().map(|ch| f.width(face, ch.encode_utf8(&mut [0; 4]))).sum::<i32>();
    for para in text.split('\n') {
        // A list item (transcript::clean gives it a bullet or a box): lines it wraps onto line up
        // with its text, not with the bullet.
        let lead = para.len() - para.trim_start_matches(' ').len();
        if let Some(m) = ["• ", "□ ", "■ "].into_iter().find(|m| para[lead..].starts_with(m)) {
            let (prefix, rest) = para.split_at(lead + m.len());
            let pw = width(prefix);
            let sw = f.width(face, " ").max(1);
            let pad = " ".repeat(((pw + sw / 2) / sw) as usize);
            for (k, l) in wrap(f, face, rest, max - pw).into_iter().enumerate() {
                out.push(if k == 0 { format!("{prefix}{l}") } else { format!("{pad}{l}") });
            }
            continue;
        }
        // A table field (see transcript::INDENT): wrap the rest, then indent every line of it.
        if let Some(rest) = para.strip_prefix(transcript::INDENT).filter(|r| !r.trim().is_empty()) {
            let ind = transcript::INDENT.to_string();
            let iw = f.width(face, &ind);
            out.extend(wrap(f, face, rest, max - iw).into_iter().map(|l| format!("{ind}{l}")));
            continue;
        }
        let mut line = String::new();
        let mut w = 0;
        for word in words(para) {
            let ww = width(word);
            // A Latin word that would cross the edge moves whole to the next line, if it fits there.
            if w + ww > max && !line.is_empty() && word.chars().count() > 1 && ww <= max {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            for ch in word.chars() {
                let cw = f.width(face, ch.encode_utf8(&mut [0; 4]));
                // Closing punctuation never starts a line: let it hang past the edge instead.
                let hangs = "，。、；：！？）」』”’》】…,.;:!?)".contains(ch);
                if w + cw > max && !line.is_empty() && !hangs {
                    out.push(std::mem::take(&mut line));
                    w = 0;
                }
                if ch == ' ' && line.is_empty() {
                    continue; // no leading space on a wrapped line
                }
                line.push(ch);
                w += cw;
            }
        }
        out.push(line);
    }
    out
}

/// Splits text into wrap units: runs of Latin letters/digits (with `_ . -` inside a run) stay
/// together; every other character, including CJK and path separators, is a unit of its own.
fn words(s: &str) -> Vec<&str> {
    let latin = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in s.char_indices() {
        match (latin(c), start) {
            (true, None) => start = Some(i),
            (true, Some(_)) => {}
            (false, st) => {
                if let Some(b) = st {
                    out.push(&s[b..i]);
                    start = None;
                }
                out.push(&s[i..i + c.len_utf8()]);
            }
        }
    }
    if let Some(b) = start {
        out.push(&s[b..]);
    }
    out
}

const CONV_LINE_H: i32 = 15;
const CONV_TOP: i32 = 38;

/// Conversation view of one session (its last `transcript::TURNS` turns), full width, one page
/// at a time. `start` is the first line shown; None shows the newest lines.
/// Returns (page, pages, lines), page counted from 1.
fn detail_view(c: &mut Canvas, f: &Fonts, st: &State, s: &Session, name: &str) -> (usize, usize, usize, u64) {
    let conv = s.transcript.as_deref().map(transcript::read).unwrap_or_default();
    let end = conv.end();
    // What arrived since the previous batch gets a bar in the left margin, so a refresh shows
    // where it picks up. (Not bold: the 12 px CJK face has no bold, and the fake one smudges.)
    let new_from = st.new_from(&s.id, end);
    let start = st.scroll;

    // Black header band: status stamp (white), project and AI title.
    c.fill(0, 0, c.w, 28, true);
    stamp(c, f, 8, 14, s.phase, false);
    let header = match &conv.title {
        Some(t) => format!("{name}  {t}"),
        None => name.to_string(),
    };
    let header = f.fit(Face::Label, &header, c.w - 58);
    c.text(f, 50, mid(f, Face::Label, 14), Face::Label, &header, false);

    // (bold, new, text) per screen line; a blank line before each user turn. Bold: the
    // user's words (prompts, answers). New: arrived since the previous batch.
    let mut lines: Vec<(bool, bool, String)> = Vec::new();
    // Tool calls (Bash, Read, Edit...) are not in `items`: only what was said is shown.
    for it in &conv.items {
        let user = it.who != transcript::Who::Assistant;
        let new = it.pos >= new_from;
        let face = if user { Face::Label } else { Face::Body };
        let prefix = if it.who == transcript::Who::User { "> " } else { "" };
        if it.who == transcript::Who::User && !lines.is_empty() {
            lines.push((false, false, String::new()));
        }
        for (k, l) in wrap(f, face, &format!("{prefix}{}", it.text), c.w - 16).into_iter().enumerate() {
            // Continuation lines of a user message keep the bold face but not the marker.
            lines.push((user, new, if k == 0 || !user { l } else { format!("  {l}") }));
        }
    }
    if lines.is_empty() {
        c.text_center(f, c.w / 2, c.h / 2 - 10, Face::Body, "没有找到这个会话的对话记录", true);
        return (1, 1, 0, end);
    }
    // Pages are cut back from the newest line, so the newest page is always full and
    // pages never overlap (except the oldest, which shows the first full screen).
    let n = lines.len();
    let newest = n.saturating_sub(c.conv_lines());
    let start = start.map_or(newest, |s| s.min(newest));
    let last = (start + c.conv_lines()).min(n);
    let pages = n.div_ceil(c.conv_lines()).max(1);
    let page = pages - (n - last).div_ceil(c.conv_lines());
    for (k, (bold, new, l)) in lines[start..last].iter().enumerate() {
        let y = CONV_TOP + k as i32 * CONV_LINE_H;
        let face = if *bold { Face::Label } else { Face::Body };
        c.text(f, 8, y, face, l, true);
        if *new {
            // Full line height, so consecutive new lines join into one bar.
            c.fill(0, y, 3, CONV_LINE_H, true);
        }
    }
    // Page position bar on the right edge.
    if newest > 0 {
        let track = c.conv_lines() as i32 * CONV_LINE_H;
        let thumb = (track / pages as i32).max(8);
        let pos = (track - thumb) * start as i32 / newest as i32;
        c.fill(c.w - 3, CONV_TOP + pos, 3, thumb, true);
    }
    (page, pages, n, end)
}

/// Black title band shared by the full-screen views: a white stamp-like tag and a title.
fn band(c: &mut Canvas, f: &Fonts, tag: &str, title: &str) {
    c.fill(0, 0, c.w, 28, true);
    let tw = f.width(Face::Label, tag) + 10;
    c.fill(8, 5, tw, 18, false);
    c.text(f, 13, mid(f, Face::Label, 14), Face::Label, tag, true);
    let title = f.fit(Face::Label, title, c.w - 26 - tw);
    c.text(f, 18 + tw, mid(f, Face::Label, 14), Face::Label, &title, false);
}

fn footer(c: &mut Canvas, f: &Fonts, left: &str, right: &str) {
    c.fill(0, c.foot() - 11, c.w, 1, true);
    let left = c.keys(left);
    c.text(f, 8, mid(f, Face::Body, c.foot()), Face::Body, &left, true);
    c.text_right(f, c.w - 8, mid(f, Face::Body, c.foot()), Face::Body, right, true);
}

/// Text block between the band and the footer: big type when it fits, else body type.
fn text_block(c: &mut Canvas, f: &Fonts, text: &str) {
    let (top, bottom) = (40, c.foot() - 18);
    let big = wrap(f, Face::Head, text, c.w - 24);
    let (face, lines, lh) = if big.len() as i32 * 30 <= bottom - top {
        (Face::Head, big, 30)
    } else {
        (Face::Body, wrap(f, Face::Body, text, c.w - 24), CONV_LINE_H)
    };
    let max = ((bottom - top) / lh) as usize;
    for (k, l) in lines.iter().take(max).enumerate() {
        let l = if k + 1 == max && lines.len() > max { format!("{l}…") } else { l.clone() };
        c.text(f, 12, top + k as i32 * lh, face, &l, true);
    }
}

fn voice_view(c: &mut Canvas, f: &Fonts, v: &Voice, target: &str) {
    match &v.stage {
        VoiceStage::Reply(_) => band(c, f, "助手", "回答"),
        _ => band(c, f, "语音", &format!("发给 {target}")),
    }
    let centre = |c: &mut Canvas, big: &str, small: &str| {
        c.text_center(f, c.w / 2, c.h / 2 - 40, Face::Head, big, true);
        c.text_center(f, c.w / 2, c.h / 2, Face::Body, small, true);
    };
    match &v.stage {
        VoiceStage::Listening => {
            centre(c, "正在听…", "说完松开确认键");
            footer(c, f, "上 取消", "");
        }
        VoiceStage::Transcribing => {
            centre(c, "正在识别…", "本机 Whisper，几秒钟");
            footer(c, f, "上 取消", "");
        }
        VoiceStage::Confirm(text) => {
            text_block(c, f, text);
            footer(c, f, "OK 发送   上 取消   下 换会话", "");
        }
        VoiceStage::Sending if target == "助手" => {
            centre(c, "助手处理中…", "打开工程、查找文件需要十几秒");
            footer(c, f, "上 取消", "");
        }
        VoiceStage::Sending => centre(c, "正在发送…", ""),
        VoiceStage::Reply(text) => {
            text_block(c, f, text);
            footer(c, f, "OK 关闭   按住 OK 继续说", "");
        }
        VoiceStage::Done { ok: true, .. } => centre(c, "已发送", "Claude 会把它当作另一个会话发来的消息"),
        VoiceStage::Done { ok: false, msg } => centre(c, "没有发出去", msg),
    }
}

/// AskUserQuestion on the device: the question, its options and a way back to the computer.
fn question_view(c: &mut Canvas, f: &Fonts, p: &PermPrompt, name: &str) {
    band(c, f, "提问", name);
    let q = &p.questions[p.step];
    let mut y = 38;
    for l in wrap(f, Face::Label, &q.text, c.w - 24).iter().take(4) {
        c.text(f, 12, y, Face::Label, l, true);
        y += CONV_LINE_H;
    }
    y += 6;
    let rows: Vec<&str> = q.options.iter().map(String::as_str).chain(["在电脑上回答"]).collect();
    let row_h = ((c.foot() - 14 - y) / rows.len() as i32).clamp(16, 26);
    for (k, opt) in rows.iter().enumerate() {
        let on = k == p.cursor;
        if on {
            c.fill(8, y, c.w - 16, row_h - 2, true);
        }
        let last = k + 1 == rows.len();
        let text = f.fit(Face::Body, &format!("{} {opt}", if last { "↩" } else { "·" }), c.w - 32);
        c.text(f, 16, y + (row_h - 2 - f.height(Face::Body)) / 2, Face::Body, &text, !on);
        y += row_h;
    }
    let step = if p.questions.len() > 1 { format!("第 {}/{} 题", p.step + 1, p.questions.len()) } else { String::new() };
    footer(c, f, "上/下 选择   OK 确定", &step);
}

fn perm_view(c: &mut Canvas, f: &Fonts, p: &PermPrompt, name: &str, more: usize) {
    if !p.questions.is_empty() {
        return question_view(c, f, p, name);
    }
    band(c, f, "批准", name);
    c.text(f, 12, 38, Face::Title, &f.fit(Face::Title, &p.tool, c.w - 24), true);
    // The ways to answer sit at the bottom; the tool's details fill what is left above.
    let row_h = 20;
    let rows_top = c.foot() - 14 - row_h * p.choices.len() as i32;
    let lines = wrap(f, Face::Body, &p.detail, c.w - 24);
    let max = (((rows_top - 4 - 68) / CONV_LINE_H).max(1)) as usize;
    for (k, l) in lines.iter().take(max).enumerate() {
        let l = if k + 1 == max && lines.len() > max { format!("{l}…") } else { l.clone() };
        c.text(f, 12, 68 + k as i32 * CONV_LINE_H, Face::Body, &l, true);
    }
    for (k, ch) in p.choices.iter().enumerate() {
        let y = rows_top + k as i32 * row_h;
        let on = k == p.cursor;
        if on {
            c.fill(8, y, c.w - 16, row_h - 2, true);
        }
        let mark = if ch.decision.is_none() { "↩" } else { "·" };
        let text = f.fit(Face::Body, &format!("{mark} {}", ch.label), c.w - 32);
        c.text(f, 16, y + (row_h - 2 - f.height(Face::Body)) / 2, Face::Body, &text, !on);
    }
    let right = if more > 0 { format!("还有 {more} 个") } else { "30 秒后交回 VS Code".into() };
    footer(c, f, "上/下 选择   OK 确定", &right);
}

/// What drawing learned about the open conversation view, for the state to keep.
#[derive(Default)]
pub struct Drawn {
    /// Line count (the key handler needs it for paging); 0 if no conversation is open.
    pub conv_lines: usize,
    /// (session, end of the visible conversation), for `State::note_seen`.
    pub conv_end: Option<(String, u64)>,
    /// Conversation lines per page (depends on the orientation).
    pub page_lines: usize,
}

impl Drawn {
    pub fn apply(self, st: &mut State) {
        st.conv_lines = self.conv_lines;
        st.page_lines = self.page_lines;
        if let Some((id, end)) = self.conv_end {
            st.note_seen(&id, end);
        }
    }
}

/// The screen, upright for a device standing `rot` (see `config::Rotation`); turn it with
/// `Canvas::to_panel` before pushing.
pub fn render(st: &State, f: &Fonts, now: DateTime<Local>, rot: u16) -> (Canvas, Drawn) {
    let mut d = Drawn::default();
    let c = draw(st, f, now, &mut d, matches!(rot, 90 | 270));
    (c, d)
}

fn draw(st: &State, f: &Fonts, now: DateTime<Local>, drawn: &mut Drawn, portrait: bool) -> Canvas {
    let mut c = Canvas::new(portrait);
    drawn.page_lines = c.conv_lines();
    let sessions = st.ordered();
    let names = display_names(&sessions);
    let name_of = |id: &str| {
        if id == crate::assistant::ID {
            return "助手".to_string();
        }
        sessions.iter().position(|s| s.id == id).map_or_else(
            || st.sessions.get(id).map_or_else(|| "（会话已关闭）".to_string(), |s| s.project()),
            |i| names[i].clone(),
        )
    };

    // Full-screen views on top of everything: voice, then permission requests.
    if let Some(v) = &st.voice {
        let target = v.target.as_deref().map_or_else(|| "（没有会话）".to_string(), |t| name_of(t));
        voice_view(&mut c, f, v, &target);
        return c;
    }
    if let Some(p) = st.perms.first() {
        perm_view(&mut c, f, p, &name_of(&p.session), st.perms.len() - 1);
        return c;
    }
    let sel = st.selected.as_ref().and_then(|id| sessions.iter().position(|s| &s.id == id));
    let waiting = |k: usize, s: &Session| Some(k) != sel && matches!(s.phase, Phase::NeedsPermission | Phase::WaitingInput);

    if let (Some(i), true) = (sel, st.detail) {
        let (page, pages, n, end) = detail_view(&mut c, f, st, sessions[i], &names[i]);
        drawn.conv_lines = n;
        drawn.conv_end = Some((sessions[i].id.clone(), end));
        c.fill(0, c.foot() - 11, c.w, 1, true);
        // Right side, from the edge: clock, device status, page counter, then the "others waiting" tag.
        let fy = mid(f, Face::Body, c.foot());
        let clock = now.format("%H:%M").to_string();
        c.text_right(f, c.w - 8, fy, Face::Body, &clock, true);
        let mut x = c.w - 8 - f.width(Face::Body, &clock) - 12;
        // Battery and Wi-Fi, as on the list page (the reading is hidden behind this page).
        if let Some(d) = &st.device {
            let top = c.foot() - ICON_H / 2;
            x = device_status(&mut c, f, x, top, true, d) - 12;
        }
        let counter = format!("{page}/{pages} 页");
        c.text_right(f, x, fy, Face::Label, &counter, true);
        x -= f.width(Face::Label, &counter) + 12;
        let mut left = c.keys("OK 返回   上/下 翻页   按住 OK 说话");
        // The list is hidden here: flag other sessions that need the user.
        let others = sessions.iter().enumerate().filter(|&(k, s)| waiting(k, s)).count();
        if others > 0 {
            let tag = format!("另有 {others} 个在等你");
            let w = f.width(Face::Label, &tag) + 10;
            x -= w;
            c.fill(x, c.foot() - 9, w, 19, true);
            c.text(f, x + 5, mid(f, Face::Label, c.foot()), Face::Label, &tag, false);
        }
        // Too long for the room left: tighter spacing first, then drop hints, paging last.
        for short in ["OK 返回  上/下 翻页  按住 OK 说话", "OK 返回   上/下 翻页", "OK 返回"] {
            if 8 + f.width(Face::Body, &left) > x - 6 {
                left = c.keys(short);
            }
        }
        c.text(f, 8, fy, Face::Body, &left, true);
        return c;
    }

    // Landscape: usage and clock in the black spine on the left. Portrait: in a band on top.
    let (left, y0) = if c.portrait() { (8, top_band(&mut c, f, st, now)) } else {
        spine(&mut c, f, st, now);
        (PANEL, 0)
    };

    // Headline + page counter, then a heavy rule.
    let top = y0 + 46;
    let avail = c.foot() - 11 - top;
    let per_page = ((avail / 44).max(1)) as usize;
    // Landscape rows are 44 px; portrait ones share out the height that is left, so the
    // list reaches down to the footer instead of stopping short of it.
    let row_h = if c.portrait() { (avail / per_page as i32).min(56) } else { 44 };
    c.text(f, left, y0 + 8, Face::Head, &headline(&sessions), true);
    let pages = sessions.len().div_ceil(per_page).max(1);
    let page = sel.map_or(0, |i| i / per_page).min(pages - 1);
    let count = if pages > 1 { format!("{}/{}", page + 1, pages) } else { format!("共 {}", sessions.len()) };
    if !sessions.is_empty() {
        c.text_right(f, c.w - 8, mid(f, Face::Body, y0 + 22), Face::Body, &count, true);
    }
    c.fill(left, y0 + 40, c.w - left, 2, true);

    if sessions.is_empty() {
        c.text(f, left, y0 + 60, Face::Body, "在 VS Code 里和 Claude 对话，", true);
        c.text(f, left, y0 + 78, Face::Body, "会话就会出现在这里。", true);
    }

    for (k, s) in sessions.iter().enumerate().skip(page * per_page).take(per_page) {
        let y = top + (k % per_page) as i32 * row_h;
        session_row(&mut c, f, left, y, row_h, s, &names[k], sel == Some(k), now);
        if (k + 1) % per_page != 0 && k + 1 < sessions.len() && sel != Some(k) && sel != Some(k + 1) {
            let right = c.w - 8;
            dotted(&mut c, left, right, y + row_h - 1, true);
        }
    }

    // Key hints for the current state.
    let hint = match sel {
        Some(_) => "上/下 选择   OK 看对话   按住 OK 说话",
        None if !sessions.is_empty() => "OK 选择会话   按住 OK 说话",
        None => "按住 OK 说话",
    };
    let hint = c.keys(hint);
    c.text(f, left, mid(f, Face::Body, c.foot()), Face::Body, &hint, true);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_rotation_keeps_the_top_left_corner_where_the_viewer_sees_it() {
        // Mark the upright picture's top-left pixel, then find it on the panel (keys on the
        // panel's right edge, panel's own top-left at (0, 0)). Standing with the keys on top,
        // the panel's top-right corner is the viewer's top-left; keys at the bottom, its
        // bottom-left; upside down, its bottom-right.
        for (rot, want) in [(0, (0, 0)), (180, (W - 1, H - 1)), (90, (W - 1, 0)), (270, (0, H - 1))] {
            let mut c = Canvas::new(matches!(rot, 90 | 270));
            c.set(0, 0, true);
            let p = c.to_panel(rot);
            assert_eq!((p.w, p.h), (W, H));
            let at: Vec<(i32, i32)> = (0..H).flat_map(|y| (0..W).map(move |x| (x, y))).filter(|&(x, y)| p.get(x, y)).collect();
            assert_eq!(at, vec![want], "rotation {rot}");
        }
    }
}
