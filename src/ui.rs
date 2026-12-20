//! Look of the QO-ALL window: colours, theme and the controls, drawn as those of a desktop
//! instrument program: grouped panels, raised keys that light up when on, meters with
//! scales, and tables with headings.

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, CornerRadius, FontFamily, FontId, Pos2, Rect, Response, RichText, Sense, Stroke, Ui, Vec2, pos2, vec2};

/// Two palettes: dark (neutral greys, amber keys) and light (light greys, blue keys). The
/// one in use is chosen at run time.
#[allow(non_snake_case)]
pub mod palette {
    use std::sync::atomic::{AtomicBool, Ordering};

    use eframe::egui::Color32;

    static LIGHT: AtomicBool = AtomicBool::new(false);

    pub fn set_light(on: bool) {
        LIGHT.store(on, Ordering::Relaxed);
    }

    pub fn light() -> bool {
        LIGHT.load(Ordering::Relaxed)
    }

    fn pick(dark: u32, day: u32) -> Color32 {
        let c = if light() { day } else { dark };
        Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
    }

    /// The window, its groups, their headings, and the lines around them.
    pub fn BG() -> Color32 { pick(0x3b3e41, 0xd4d5d3) }
    pub fn CARD() -> Color32 { pick(0x484b4f, 0xe6e6e3) }
    pub fn RAISED() -> Color32 { pick(0x3f4246, 0xd9dad7) }
    pub fn BORDER() -> Color32 { pick(0x2a2c2f, 0xa7a9a7) }
    /// Fields, tables and the spectrum; a table's second rows.
    pub fn DEEP() -> Color32 { pick(0x1b1d1f, 0xffffff) }
    pub fn DEEP2() -> Color32 { pick(0x222528, 0xf3f4f2) }
    pub fn GRID() -> Color32 { pick(0x2b2f32, 0xdee0e0) }
    pub fn TEXT() -> Color32 { pick(0xe6e7e6, 0x1d1f20) }
    pub fn MUTED() -> Color32 { pick(0xb0b4b6, 0x55595b) }
    pub fn DIM() -> Color32 { pick(0x8b9092, 0x7d8182) }
    /// Keys: top and bottom of the face, the outline, and the face when on.
    pub fn KEY_TOP() -> Color32 { pick(0x5f6368, 0xfcfcfa) }
    pub fn KEY_FOOT() -> Color32 { pick(0x4c5054, 0xe0e1de) }
    pub fn KEY_LINE() -> Color32 { pick(0x26282a, 0x9c9f9d) }
    pub fn LIT() -> Color32 { pick(0xcd9735, 0x2b5d97) }
    /// Receiving: cream (ink on the light theme). Transmitting and cautions: amber. Red
    /// is kept for being on the air, errors and what is forbidden.
    pub fn RX() -> Color32 { pick(0xe9ecdf, 0x14171a) }
    pub fn TX() -> Color32 { pick(0xf0b04c, 0x9c4d00) }
    pub fn ALERT() -> Color32 { pick(0xff8076, 0xb3261c) }
    pub fn GOOD() -> Color32 { pick(0x8fce7d, 0x2c7a2f) }
    pub fn BLUE() -> Color32 { pick(0x9cc3e6, 0x2b5d97) }
    /// The spectrum's line.
    pub fn TRACE() -> Color32 { pick(0xdee2d0, 0x18345c) }
    /// A picked row of a table.
    pub fn PICKED() -> Color32 { pick(0x3c5470, 0xc9dcf0) }
    /// Strongest text.
    pub fn STRONG() -> Color32 { pick(0xffffff, 0x0c0e10) }
    /// Background of being on the air and of errors.
    pub fn ALERT_BG() -> Color32 { pick(0x571c19, 0xf7d9d4) }
}
use palette::*;

/// Red of a key that is on for transmitting.
const LIT_RED: Color32 = Color32::from_rgb(0xc2, 0x37, 0x2c);

/// Body text of the window.
const SIZE: f32 = 12.5;

/// The heavier weight of the window's font.
pub fn semi(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semi".into()))
}

/// The system's own interface font (Segoe UI on Windows, Noto or DejaVu Sans on Linux) in
/// front of egui's, which stay for what is missing in it.
fn load_fonts(ctx: &egui::Context) {
    let windows = std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into())).join("Fonts");
    let linux = std::path::Path::new("/usr/share/fonts/truetype");
    let pairs = [
        (windows.join("segoeui.ttf"), windows.join("seguisb.ttf")),
        (linux.join("noto/NotoSans-Regular.ttf"), linux.join("noto/NotoSans-Bold.ttf")),
        (linux.join("dejavu/DejaVuSans.ttf"), linux.join("dejavu/DejaVuSans-Bold.ttf")),
    ];
    let mut fonts = egui::FontDefinitions::default();
    let mut heavy = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Some((regular, bold)) = pairs.iter().find_map(|(a, b)| std::fs::read(a).ok().map(|a| (a, std::fs::read(b).ok()))) {
        fonts.font_data.insert("system".into(), Arc::new(egui::FontData::from_owned(regular)));
        if let Some(f) = fonts.families.get_mut(&FontFamily::Proportional) {
            f.insert(0, "system".into());
        }
        heavy.insert(0, "system".into());
        if let Some(bold) = bold {
            fonts.font_data.insert("system-semi".into(), Arc::new(egui::FontData::from_owned(bold)));
            heavy.insert(0, "system-semi".into());
        }
    }
    fonts.families.insert(FontFamily::Name("semi".into()), heavy);
    ctx.set_fonts(fonts);
}

/// Fonts and theme, once at the start.
pub fn set_up(ctx: &egui::Context) {
    load_fonts(ctx);
    apply_theme(ctx);
}

pub fn apply_theme(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        let mut v = if light() { egui::Visuals::light() } else { egui::Visuals::dark() };
        let radius = CornerRadius::same(2);
        v.panel_fill = BG();
        v.window_fill = CARD();
        v.extreme_bg_color = DEEP();
        v.faint_bg_color = DEEP2();
        v.window_corner_radius = CornerRadius::same(3);
        v.menu_corner_radius = radius;
        v.window_stroke = Stroke::new(1.0, BORDER());
        v.selection.bg_fill = PICKED();
        v.selection.stroke = Stroke::new(1.0, STRONG());
        v.hyperlink_color = BLUE();
        v.handle_shape = egui::style::HandleShape::Rect { aspect_ratio: 0.55 };
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER());
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT());
        v.widgets.noninteractive.corner_radius = radius;
        let rest = mix(KEY_TOP(), KEY_FOOT(), 0.5);
        let hover = mix(rest, STRONG(), if light() { 0.07 } else { 0.1 });
        let press = mix(rest, Color32::BLACK, 0.15);
        for (w, fill) in [(&mut v.widgets.inactive, rest), (&mut v.widgets.hovered, hover), (&mut v.widgets.active, press), (&mut v.widgets.open, hover)] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.corner_radius = radius;
            w.expansion = 0.0;
            w.bg_stroke = Stroke::new(1.0, KEY_LINE());
            w.fg_stroke = Stroke::new(1.0, TEXT());
        }
        style.visuals = v;
        style.text_styles.insert(egui::TextStyle::Body, FontId::proportional(SIZE));
        style.text_styles.insert(egui::TextStyle::Button, FontId::proportional(SIZE));
        style.text_styles.insert(egui::TextStyle::Small, FontId::proportional(11.0));
        style.text_styles.insert(egui::TextStyle::Heading, semi(15.0));
        style.spacing.item_spacing = vec2(6.0, 4.0);
        style.spacing.button_padding = vec2(8.0, 2.0);
        style.spacing.interact_size.y = 22.0;
        style.spacing.slider_width = 140.0;
    });
}

// ---- Groups ---------------------------------------------------------------------------

const HEAD: f32 = 22.0;

/// The shapes of a group over `rect`: its face, its heading band and the lines.
fn frame(rect: Rect) -> egui::Shape {
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), HEAD));
    let line = Stroke::new(1.0, BORDER());
    egui::Shape::Vec(vec![
        egui::Shape::rect_filled(rect, CornerRadius::ZERO, CARD()),
        egui::Shape::rect_filled(head, CornerRadius::ZERO, RAISED()),
        egui::Shape::line_segment([head.left_bottom(), head.right_bottom()], line),
        egui::Shape::rect_stroke(rect, CornerRadius::ZERO, line, egui::StrokeKind::Inside),
    ])
}

/// A titled group of controls as wide as the column and as tall as its content; `note` is
/// said at the right of its heading.
pub fn group<R>(ui: &mut Ui, title: &str, note: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let width = ui.available_width();
    let under = ui.painter().add(egui::Shape::Noop);
    let shown = egui::Frame::new().inner_margin(egui::Margin { left: 8, right: 8, top: HEAD as i8 + 7, bottom: 8 }).show(ui, |ui| {
        ui.set_width(width - 16.0);
        add(ui)
    });
    let rect = shown.response.rect;
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), HEAD));
    let p = ui.painter();
    p.set(under, frame(rect));
    p.text(head.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, title, semi(12.0), TEXT());
    p.text(head.right_center() - vec2(8.0, 0.0), Align2::RIGHT_CENTER, note, FontId::proportional(11.5), MUTED());
    shown.inner
}

/// A titled group of a given size: its heading and its content, to be filled.
pub fn pane(ui: &mut Ui, size: Vec2, margin: f32) -> (Ui, Ui) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().add(frame(rect));
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), HEAD));
    let body = Rect::from_min_max(pos2(rect.left() + 1.0, head.bottom() + 1.0), rect.max - vec2(1.0, 1.0));
    let mut h = ui.new_child(egui::UiBuilder::new().id_salt("head").max_rect(head.shrink2(vec2(8.0, 1.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
    h.set_clip_rect(head.intersect(ui.clip_rect()));
    let mut b = ui.new_child(egui::UiBuilder::new().id_salt("body").max_rect(body.shrink(margin)).layout(egui::Layout::top_down(egui::Align::Min)));
    b.set_clip_rect(body.intersect(ui.clip_rect()));
    (h, b)
}

/// The title in a pane's heading.
pub fn title(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).font(semi(12.0)).color(TEXT()));
}

/// A section's heading in the settings.
pub fn caption(ui: &mut Ui, text: impl Into<String>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), HEAD), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, RAISED());
    ui.painter().text(rect.left_center() + vec2(6.0, 0.0), Align2::LEFT_CENTER, text.into(), semi(12.0), TEXT());
}

/// A small coloured tag.
pub fn tag(ui: &mut Ui, text: impl Into<String>, fg: Color32, bg: Color32) -> Response {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(1))
        .inner_margin(egui::Margin::symmetric(5, 0))
        .show(ui, |ui| ui.label(RichText::new(text).size(11.5).color(fg)))
        .response
}

// ---- Keys -----------------------------------------------------------------------------

/// A raised key of a given size, lit while `on` (red when its colour is `ALERT`).
pub fn key(ui: &mut Ui, text: &str, on: bool, color: Color32, size: Vec2) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, on, text));
    let (mut top, mut foot, ink) = if on {
        let lit = if color == ALERT() { LIT_RED } else { LIT() };
        let ink = if light() || color == ALERT() { Color32::WHITE } else { rgb(0x1b1404) };
        (mix(lit, Color32::WHITE, 0.10), mix(lit, Color32::BLACK, 0.08), ink)
    } else {
        (KEY_TOP(), KEY_FOOT(), if enabled { TEXT() } else { DIM() })
    };
    if response.is_pointer_button_down_on() {
        std::mem::swap(&mut top, &mut foot);
    } else if response.hovered() {
        top = mix(top, Color32::WHITE, 0.10);
        foot = mix(foot, Color32::WHITE, 0.10);
    }
    let p = ui.painter();
    face(p, rect.shrink(0.5), top, foot);
    p.rect_stroke(rect, CornerRadius::same(2), Stroke::new(1.0, KEY_LINE()), egui::StrokeKind::Inside);
    let font = if size.y > 40.0 { semi(19.0) } else if on { semi(SIZE) } else { FontId::proportional(SIZE) };
    p.with_clip_rect(rect.shrink(1.0).intersect(p.clip_rect())).text(rect.center(), Align2::CENTER_CENTER, text, font, ink);
    response
}

const KEY: f32 = 24.0;

/// Keys side by side over the whole width, `columns` in a row. Returns the one clicked.
pub fn keys(ui: &mut Ui, items: &[(&str, bool)], columns: usize) -> Option<usize> {
    let mut clicked = None;
    let gap = 3.0;
    let width = ((ui.available_width() - gap * (columns as f32 - 1.0)) / columns as f32).floor();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(gap, gap);
        for (r, row) in items.chunks(columns).enumerate() {
            ui.horizontal(|ui| {
                for (i, (text, on)) in row.iter().enumerate() {
                    if key(ui, text, *on, LIT(), vec2(width, KEY)).clicked() {
                        clicked = Some(r * columns + i);
                    }
                }
            });
        }
    });
    clicked
}

/// A key as wide as its text; returns true when clicked.
pub fn choice(ui: &mut Ui, text: &str, on: bool, color: Color32) -> bool {
    choice_response(ui, text, on, color).clicked()
}

/// `choice`, with the whole response (for a hover text).
pub fn choice_response(ui: &mut Ui, text: &str, on: bool, color: Color32) -> Response {
    let w = ui.painter().layout_no_wrap(text.to_string(), semi(SIZE), TEXT()).size().x;
    key(ui, text, on, color, vec2((w + 18.0).ceil(), KEY))
}

/// A low key for a pane's heading.
pub fn small_key(ui: &mut Ui, text: &str, on: bool) -> Response {
    let w = ui.painter().layout_no_wrap(text.to_string(), semi(SIZE), TEXT()).size().x;
    key(ui, text, on, LIT(), vec2((w + 14.0).ceil(), 18.0))
}

/// The PTT key over the whole width: red on the air, the time left before the time-out
/// timer (`left`, 1 to 0) running down along its foot.
pub fn ptt_key(ui: &mut Ui, on: bool, enabled: bool, left: Option<f32>) -> bool {
    let size = vec2(ui.available_width(), 62.0);
    let r = ui.add_enabled_ui(enabled || on, |ui| key(ui, "PTT", on, ALERT(), size)).inner;
    if let Some(left) = left {
        let bar = Rect::from_min_max(pos2(r.rect.left() + 1.0, r.rect.bottom() - 6.0), r.rect.max - vec2(1.0, 1.0));
        let p = ui.painter();
        p.rect_filled(bar, CornerRadius::ZERO, Color32::from_black_alpha(110));
        let left = left.clamp(0.0, 1.0);
        let color = if left < 0.15 { Color32::WHITE } else { rgb(0xf0b04c) };
        p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * left, bar.height())), CornerRadius::ZERO, color);
    }
    r.clicked()
}

// ---- Sliders --------------------------------------------------------------------------

/// A slot with a square handle for a value at `t` (0..1); returns the new place while it
/// is dragged or clicked.
fn rail(ui: &mut Ui, width: f32, t: f32) -> (Option<f32>, Response) {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 18.0), Sense::click_and_drag());
    let half = 4.5;
    let (a, b) = (rect.left() + half, rect.right() - half);
    let moved = response
        .interact_pointer_pos()
        .filter(|_| response.dragged() || response.clicked())
        .map(|p| ((p.x - a) / (b - a).max(1.0)).clamp(0.0, 1.0));
    let t = moved.unwrap_or(t).clamp(0.0, 1.0);
    let p = ui.painter();
    let slot = Rect::from_min_max(pos2(rect.left(), rect.center().y - 2.0), pos2(rect.right(), rect.center().y + 2.0));
    p.rect_filled(slot, CornerRadius::ZERO, DEEP());
    p.rect_stroke(slot, CornerRadius::ZERO, Stroke::new(1.0, KEY_LINE()), egui::StrokeKind::Inside);
    if ui.is_enabled() {
        let knob = Rect::from_center_size(pos2(a + (b - a) * t, rect.center().y), vec2(2.0 * half, 16.0));
        let lift = if response.hovered() || response.dragged() { 0.15 } else { 0.0 };
        face(p, knob, mix(KEY_TOP(), Color32::WHITE, 0.08 + lift), mix(KEY_FOOT(), Color32::WHITE, 0.08 + lift));
        p.rect_stroke(knob, CornerRadius::same(1), Stroke::new(1.0, if light() { DIM() } else { rgb(0x17181a) }), egui::StrokeKind::Outside);
    }
    (moved, response)
}

/// The name in front of a control, in a column.
pub fn name(ui: &mut Ui, text: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(74.0, 22.0), Sense::hover());
    let color = if ui.is_enabled() { TEXT() } else { DIM() };
    ui.painter().with_clip_rect(rect.intersect(ui.clip_rect())).text(rect.left_center(), Align2::LEFT_CENTER, text, FontId::proportional(SIZE), color);
    response
}

/// Name, slider and the value, which can be dragged or typed too.
pub fn slider(ui: &mut Ui, label: &str, value: f64, range: std::ops::RangeInclusive<f64>, step: f64, unit: &str) -> (f64, Response) {
    let (lo, hi) = (*range.start(), *range.end());
    let mut v = value;
    let response = ui
        .horizontal(|ui| {
            let n = name(ui, label);
            let (moved, r) = rail(ui, (ui.available_width() - 70.0).max(30.0), ((value - lo) / (hi - lo)) as f32);
            if let Some(t) = moved {
                v = ((lo + t as f64 * (hi - lo)) / step).round() * step;
            }
            let decimals = if step < 1.0 { 1 } else { 0 };
            let d = egui::DragValue::new(&mut v).range(range).speed(step * 0.5).suffix(unit).min_decimals(decimals).max_decimals(decimals);
            let d = ui.add_sized(vec2(64.0, 20.0), d);
            n | r | d
        })
        .inner;
    (v.clamp(lo, hi), response)
}

// ---- Meters ---------------------------------------------------------------------------

/// A level with its name, reading and a scale: green, amber from `warn`, red from `bad`.
/// `mark` is a line of its own over the bar (the VOX threshold).
pub struct Meter<'a> {
    pub name: &'a str,
    pub reading: &'a str,
    pub value: f32,
    pub range: (f32, f32),
    pub warn: f32,
    pub bad: f32,
    pub ticks: &'a [f32],
    pub mark: Option<f32>,
}

pub fn meter(ui: &mut Ui, m: &Meter) -> Response {
    let tall = if m.ticks.is_empty() { 30.0 } else { 42.0 };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), tall), Sense::hover());
    let p = ui.painter();
    let font = FontId::proportional(12.0);
    p.text(rect.left_top(), Align2::LEFT_TOP, m.name, font.clone(), TEXT());
    p.text(rect.right_top(), Align2::RIGHT_TOP, m.reading, font, TEXT());
    let bar = Rect::from_min_size(rect.min + vec2(0.0, 17.0), vec2(rect.width(), 10.0));
    let x = |v: f32| bar.left() + bar.width() * ((v - m.range.0) / (m.range.1 - m.range.0)).clamp(0.0, 1.0);
    let part = |a: f32, b: f32| Rect::from_min_max(pos2(x(a), bar.top()), pos2(x(b), bar.bottom()));
    p.rect_filled(bar, CornerRadius::ZERO, DEEP());
    if m.bad < m.range.1 {
        p.rect_filled(part(m.bad, m.range.1), CornerRadius::ZERO, mix(DEEP(), LIT_RED, 0.25));
    }
    let (good, warn) = if light() { (rgb(0x4a9a4c), rgb(0xd08a1d)) } else { (rgb(0x7fbf6f), rgb(0xe0a23c)) };
    for (from, to, color) in [(m.range.0, m.warn, good), (m.warn, m.bad, warn), (m.bad, m.range.1, rgb(0xd5483c))] {
        let to = to.min(m.value);
        if to > from {
            p.rect_filled(part(from, to), CornerRadius::ZERO, color);
        }
    }
    if let Some(v) = m.mark {
        p.vline(x(v), bar.y_range(), Stroke::new(2.0, TX()));
    }
    p.rect_stroke(bar, CornerRadius::ZERO, Stroke::new(1.0, KEY_LINE()), egui::StrokeKind::Inside);
    for &t in m.ticks {
        let (at, align) = match x(t) {
            a if a < bar.left() + 8.0 => (bar.left(), Align2::LEFT_TOP),
            a if a > bar.right() - 8.0 => (bar.right(), Align2::RIGHT_TOP),
            a => (a, Align2::CENTER_TOP),
        };
        p.text(pos2(at, bar.bottom() + 1.0), align, format!("{t:.0}").replace('-', "−"), FontId::proportional(10.5), MUTED());
    }
    response
}

// ---- Tables ---------------------------------------------------------------------------

/// A column: its heading, its width (negative: what is left, at least as much), and whether it stands to the right.
/// Where there is little room, those with the highest `drop` go first (0: never).
pub struct Col {
    pub head: &'static str,
    pub width: f32,
    pub right: bool,
    pub drop: u8,
}

pub struct Row {
    pub cells: Vec<String>,
    pub fg: Color32,
    pub bg: Option<Color32>,
    /// A line above it.
    pub rule: bool,
}

const ROW: f32 = 18.0;

/// A table over what is left of `ui`, its newest rows at the bottom and kept in view.
/// Returns the row double clicked.
pub fn table(ui: &mut Ui, salt: &str, cols: &[Col], count: usize, row: impl Fn(usize) -> Row, tip: &str) -> Option<usize> {
    let full = ui.available_rect_before_wrap();
    let bar = 10.0;
    let mut shown: Vec<usize> = (0..cols.len()).collect();
    let need = |s: &[usize]| s.iter().map(|&i| cols[i].width.abs()).sum::<f32>();
    while need(&shown) > full.width() - bar {
        let Some(worst) = shown.iter().copied().filter(|&i| cols[i].drop > 0).max_by_key(|&i| cols[i].drop) else { break };
        shown.retain(|&i| i != worst);
    }
    let fixed: f32 = shown.iter().map(|&i| cols[i].width.max(0.0)).sum();
    let flex = shown.iter().filter(|&&i| cols[i].width < 0.0).count().max(1) as f32;
    let width = |i: usize| if cols[i].width < 0.0 { ((full.width() - bar - fixed) / flex).max(40.0) } else { cols[i].width };
    let cell = |p: &egui::Painter, r: Rect, text: &str, right: bool, font: FontId, color: Color32| {
        let p = p.with_clip_rect(r.shrink2(vec2(2.0, 0.0)).intersect(p.clip_rect()));
        if right {
            p.text(r.right_center() - vec2(6.0, 0.0), Align2::RIGHT_CENTER, text, font, color);
        } else {
            p.text(r.left_center() + vec2(6.0, 0.0), Align2::LEFT_CENTER, text, font, color);
        }
    };
    ui.painter().rect_filled(full, CornerRadius::ZERO, DEEP());
    ui.spacing_mut().item_spacing.y = 0.0;
    let (head, _) = ui.allocate_exact_size(vec2(full.width(), 20.0), Sense::hover());
    let p = ui.painter().clone();
    face(&p, head, KEY_TOP(), KEY_FOOT());
    let mut x = head.left();
    for &i in &shown {
        let r = Rect::from_min_size(pos2(x, head.top()), vec2(width(i), head.height()));
        cell(&p, r, cols[i].head, cols[i].right, FontId::proportional(12.0), TEXT());
        x += width(i);
        p.vline(x, head.y_range(), Stroke::new(1.0, KEY_LINE()));
    }
    p.hline(head.x_range(), head.bottom(), Stroke::new(1.0, KEY_LINE()));
    let mut picked = None;
    egui::ScrollArea::vertical().id_salt(salt).auto_shrink([false, false]).stick_to_bottom(true).show_rows(ui, ROW, count, |ui, range| {
        for k in range {
            let (r, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
            let Row { cells, fg, bg, rule } = row(k);
            let p = ui.painter();
            p.rect_filled(r, CornerRadius::ZERO, bg.unwrap_or(if k % 2 == 1 { DEEP2() } else { DEEP() }));
            if response.hovered() {
                p.rect_filled(r, CornerRadius::ZERO, STRONG().gamma_multiply(0.08));
            }
            if rule {
                p.hline(r.x_range(), r.top(), Stroke::new(1.0, DIM()));
            }
            let mut x = r.left();
            for &i in &shown {
                let c = Rect::from_min_size(pos2(x, r.top()), vec2(width(i), ROW));
                cell(p, c, &cells[i], cols[i].right, FontId::proportional(SIZE), fg);
                x += width(i);
            }
            if response.double_clicked() {
                picked = Some(k);
            }
            if !tip.is_empty() {
                response.on_hover_text(tip);
            }
        }
    });
    picked
}

// ---- Frequencies ----------------------------------------------------------------------

/// Display characters of a frequency at 10 Hz resolution, "10 489.725 00", with the
/// place value (Hz) of each digit, None for separators.
fn vfo_digits(hz: f64) -> Vec<(char, Option<f64>)> {
    let tens = (hz.max(0.0) / 10.0).round() as u64;
    let digits = format!("{tens:09}");
    let count = digits.len();
    let mut out = Vec::new();
    for (k, c) in digits.chars().enumerate() {
        // Place of this digit in Hz: the last one is 10 Hz.
        let place = (count - k) as i32;
        out.push((c, Some(10f64.powi(place))));
        match place {
            9 => out.push((' ', None)),
            6 => out.push(('.', None)),
            3 => out.push((' ', None)),
            _ => {}
        }
    }
    out
}

/// Big frequency display tunable digit by digit: the mouse wheel over a digit changes it
/// by that digit's place; clicking its upper half increases it, the lower half decreases
/// it. The digits above the kHz, which hardly change on the transponder, are fainter, the
/// last two smaller. Returns the change (Hz).
pub fn vfo(ui: &mut Ui, hz: f64, size: f32, color: Color32) -> f64 {
    let mut delta = 0.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let mut tone = color.gamma_multiply(0.5);
        let mut small = false;
        for (c, step) in vfo_digits(hz) {
            if step.is_some_and(|s| s < 1e6) {
                tone = color;
            }
            small |= step.is_some_and(|s| s < 1e3);
            let font = if small { semi(size * 0.66) } else { semi(size) };
            let galley = ui.painter().layout_no_wrap(c.to_string(), font, tone);
            let sense = if step.is_some() { Sense::click() } else { Sense::hover() };
            // The small ones stand on the same line as the others.
            let (cell, response) = ui.allocate_exact_size(vec2(galley.size().x, size * 1.1), sense);
            let drop = if small { size * 0.11 } else { 0.0 };
            let at = pos2(cell.left(), cell.center().y - galley.size().y / 2.0 + drop);
            if let (Some(step), true) = (step, response.hovered()) {
                ui.painter().rect_filled(cell, CornerRadius::ZERO, color.gamma_multiply(0.18));
                let steps = wheel_steps(ui).0;
                delta += steps as f64 * step;
                if let Some(pos) = response.clicked().then(|| response.interact_pointer_pos()).flatten() {
                    delta += if pos.y < cell.center().y { step } else { -step };
                }
            }
            ui.painter().galley(at, galley, tone);
        }
    });
    delta
}

/// Mouse wheel steps in this frame (up is positive) and whether Shift is held. The
/// scroll used here is consumed so it does not reach surrounding scroll areas.
pub fn wheel_steps(ui: &egui::Ui) -> (i32, bool) {
    let (steps, shift) = ui.input(|i| {
        let steps: i32 = i
            .events
            .iter()
            .filter_map(|e| match e {
                egui::Event::MouseWheel { delta, .. } => {
                    let d = delta.x + delta.y;
                    (d != 0.0).then_some(d.signum() as i32)
                }
                _ => None,
            })
            .sum();
        (steps, i.modifiers.shift)
    });
    if steps != 0 {
        ui.ctx().input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
    }
    (steps, shift)
}

fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let (a, b) = (a.to_array(), b.to_array());
    let c = |i: usize| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(c(0), c(1), c(2), c(3))
}

/// A face shaded from `top` to `foot`.
fn face(p: &egui::Painter, rect: Rect, top: Color32, foot: Color32) {
    let mut m = egui::Mesh::default();
    m.colored_vertex(rect.left_top(), top);
    m.colored_vertex(rect.right_top(), top);
    m.colored_vertex(rect.left_bottom(), foot);
    m.colored_vertex(rect.right_bottom(), foot);
    m.add_triangle(0, 1, 2);
    m.add_triangle(1, 3, 2);
    p.add(egui::Shape::mesh(m));
}

/// Where `db` (above the noise floor) sits on the S-meter scale (0..1): S1..S9 in 6 dB
/// steps over the first 60 %, then +10..+60 dB.
fn s_fraction(db: f32) -> f32 {
    if db <= 54.0 { db.max(0.0) / 54.0 * 0.6 } else { (0.6 + (db - 54.0) / 60.0 * 0.4).min(1.0) }
}

/// "S7", "S9+12".
pub fn s_units(db: f32) -> String {
    if db < 54.0 { format!("S{}", (db.max(0.0) / 6.0).floor() as i32) } else { format!("S9+{:.0}", db - 54.0) }
}

/// The S-meter over `rect`: a printed face with S units (S9 and more in red) over an S/N
/// scale in dB, one needle for both. `db` is the signal over the noise floor, so S0 is the
/// noise and S9 is 54 dB above it; `note` (the level in dBm) is said in the corner.
pub fn s_meter(ui: &Ui, rect: Rect, db: f32, note: &str) {
    let p = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let (paper, ink, grey, red) = (rgb(0xefe9d6), rgb(0x1f2122), rgb(0x55585a), rgb(0xb3241c));
    p.rect_filled(rect, CornerRadius::ZERO, paper);
    let k = rect.height() / 96.0;
    let c = pos2(rect.center().x, rect.top() + 138.0 * k);
    let on = |f: f32, r: f32| {
        let a = (-46.0 + 92.0 * f).to_radians();
        c + vec2(a.sin(), -a.cos()) * r * k
    };
    let arc = |from: f32, to: f32, r: f32, w: f32, color: Color32| {
        let pts: Vec<Pos2> = (0..=40).map(|i| on(from + (to - from) * i as f32 / 40.0, r)).collect();
        p.add(egui::Shape::line(pts, Stroke::new(w, color)));
    };
    arc(0.0, 0.6, 104.0, 1.5, ink);
    arc(0.6, 1.0, 104.5, 3.0, red);
    for s in 1..=9 {
        let f = s_fraction(6.0 * s as f32);
        p.line_segment([on(f, 104.0), on(f, if s % 2 == 1 { 112.0 } else { 109.0 })], Stroke::new(1.2, ink));
        if s % 2 == 1 {
            p.text(on(f, 120.0), Align2::CENTER_CENTER, s.to_string(), semi(11.0 * k), ink);
        }
    }
    for d in [20, 40, 60] {
        let f = s_fraction(54.0 + d as f32);
        p.line_segment([on(f, 104.0), on(f, 112.0)], Stroke::new(1.2, red));
        p.text(on(f, 120.0), Align2::CENTER_CENTER, format!("+{d}"), semi(11.0 * k), red);
    }
    arc(0.0, 1.0, 92.0, 1.0, grey);
    for d in (0..=110).step_by(10) {
        let f = s_fraction(d as f32);
        p.line_segment([on(f, 92.0), on(f, if d % 20 == 0 { 86.0 } else { 89.0 })], Stroke::new(1.0, grey));
        if d % 20 == 0 {
            p.text(on(f, 79.0), Align2::CENTER_CENTER, d.to_string(), FontId::proportional(9.5 * k), grey);
        }
    }
    p.text(pos2(rect.center().x, rect.bottom() - 4.0), Align2::CENTER_BOTTOM, "S/N dB", FontId::proportional(9.5 * k), grey);
    let f = s_fraction(db);
    let off = vec2(1.5, 1.5);
    p.line_segment([on(f, 60.0) + off, on(f, 110.0) + off], Stroke::new(1.6, Color32::from_black_alpha(45)));
    p.line_segment([on(f, 60.0), on(f, 110.0)], Stroke::new(1.6, ink));
    let font = semi(12.0 * k);
    p.text(rect.left_bottom() + vec2(7.0, -4.0), Align2::LEFT_BOTTOM, s_units(db), font.clone(), ink);
    p.text(rect.right_bottom() + vec2(-7.0, -4.0), Align2::RIGHT_BOTTOM, note, font, ink);
    p.rect_stroke(rect, CornerRadius::ZERO, Stroke::new(1.0, BORDER()), egui::StrokeKind::Inside);
}

/// Waterfall colour of a value in 0..1: black, blue, cyan, green, yellow, orange, white,
/// on both themes.
pub fn colormap(t: f32) -> Color32 {
    const STOPS: [[f32; 3]; 8] = [
        [0.0, 0.0, 16.0],
        [3.0, 12.0, 58.0],
        [8.0, 42.0, 120.0],
        [20.0, 110.0, 160.0],
        [90.0, 185.0, 120.0],
        [235.0, 205.0, 60.0],
        [245.0, 110.0, 30.0],
        [255.0, 245.0, 225.0],
    ];
    let t = t.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
    let i = (t as usize).min(STOPS.len() - 2);
    let f = t - i as f32;
    let c = |k: usize| (STOPS[i][k] + (STOPS[i + 1][k] - STOPS[i][k]) * f) as u8;
    Color32::from_rgb(c(0), c(1), c(2))
}

/// A 1-2-5 step of at least `min`.
pub fn nice_step(min: f64) -> f64 {
    let mag = 10f64.powf(min.max(1e-9).log10().floor());
    [1.0, 2.0, 5.0, 10.0].iter().map(|m| m * mag).find(|&s| s >= min).unwrap_or(10.0 * mag)
}

/// A dashed vertical line.
pub fn dashed_vline(painter: &egui::Painter, x: f32, top: f32, bottom: f32, stroke: Stroke) {
    let points = [Pos2::new(x, top), Pos2::new(x, bottom)];
    painter.extend(egui::Shape::dashed_line(&points, stroke, 5.0, 4.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vfo_groups() {
        let text: String = vfo_digits(10_489_725_000.0).iter().map(|d| d.0).collect();
        assert_eq!(text, "10 489.725 00");
        let text: String = vfo_digits(2_400_225_000.0).iter().map(|d| d.0).collect();
        assert_eq!(text, "2 400.225 00");
        let places: Vec<f64> = vfo_digits(2_400_225_000.0).iter().filter_map(|d| d.1).collect();
        assert_eq!(places.first(), Some(&1e9));
        assert_eq!(places.last(), Some(&10.0));
    }

    #[test]
    fn steps() {
        assert_eq!(nice_step(37_000.0), 50_000.0);
        assert_eq!(nice_step(1_200.0), 2_000.0);
    }
}
