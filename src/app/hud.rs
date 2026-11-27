//! Draws the editor dock card below a pin's image, the crop and stretch handles over it and
//! status messages.
use super::{
    App, Pin,
    editor::{ASPECTS, Control, Editor, FORMATS, Lossy, PRESETS, Slider, Tool, tone},
    wayland,
};
use crate::{
    Result, cutout,
    shm::{Frame, Pixels},
};
use resvg::{
    tiny_skia::{
        BlendMode, Color, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path, PathBuilder,
        Pattern, Pixmap, PixmapMut, PixmapPaint, PixmapRef, Rect as SkRect, SpreadMode, Stroke,
        Transform,
    },
    usvg::{self, fontdb},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_shm, wl_subsurface, wl_surface},
};

/// Logical size of the dock card and its gap below the image.
pub(super) const CARD_W: i32 = 536;
pub(super) const CARD_H: i32 = 120;
pub(super) const GAP: i32 = 8;
/// Margins of the dock surface around the card for its shadow and the tooltip band above it.
pub(super) const SIDE: i32 = 16;
pub(super) const BAND: i32 = 30;
const BOTTOM: i32 = 24;

const FONT: f32 = 12.0;
const SMALL: f32 = 10.5;
const PAD: f32 = 12.0;
const LABEL_W: f32 = 88.0;
const READOUT_W: f32 = 56.0;
const TAB_W: f32 = 50.0;
const ICON_W: f32 = 28.0;
/// Rows of the card as top and height: the slider, the tab controls and the tab bar.
const T1: (f32, f32) = (6.0, 28.0);
const T2: (f32, f32) = (38.0, 30.0);
const T3: (f32, f32) = (78.0, 40.0);
const RULE: f32 = 74.0;
/// Horizontal padding inside a ruler before its first and after its last tick.
pub(super) const RULER_PAD: f32 = 10.0;
/// How far from the crop frame its edges and corners can be grabbed.
const GRAB: f32 = 18.0;

const TEXT: u32 = 0xF2F2F5;
const DARK: u32 = 0x1A1A1A;
const ACCENT: u32 = 0xFFC53D;
const DANGER: u32 = 0xFF6B5E;
const SECONDARY: f32 = 0.62;
const DISABLED: f32 = 0.32;

/// A rectangle `(x, y, width, height)` in logical window pixels.
pub(super) type Rect = (f32, f32, f32, f32);
pub(super) fn contains((x, y, w, h): Rect, (px, py): (f32, f32)) -> bool {
    px >= x && py >= y && px < x + w && py < y + h
}

/// The logical card width that fits a screen `width` wide.
pub(super) fn card_width(width: i32) -> i32 {
    if width < CARD_W + 2 * SIDE {
        (width - 2 * GAP).max(320)
    } else {
        CARD_W
    }
}

/// Rendered text, cached by content, pixel size and color.
#[derive(Default)]
pub(super) struct Labels(HashMap<(String, u32, u32), Option<Pixmap>>);
impl Labels {
    fn get(&mut self, text: &str, px: f32, color: u32) -> Option<&Pixmap> {
        let key = (text.to_owned(), px.to_bits(), color);
        if self.0.len() > 512 && !self.0.contains_key(&key) {
            self.0.clear();
        }
        self.0
            .entry(key)
            .or_insert_with(|| render_text(text, px, color))
            .as_ref()
    }
    fn width(&mut self, text: &str, size: f32, scale: f32) -> f32 {
        self.get(text, size * scale, TEXT)
            .map_or(0.0, |p| p.width() as f32 / scale)
    }
}

/// The bundled fallback font when there is one, so labels look the same everywhere.
fn fonts() -> Arc<fontdb::Database> {
    static FONTS: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut db = fontdb::Database::new();
            if option_env!("PERCH_FALLBACK_FONT").is_none_or(|f| db.load_font_file(f).is_err()) {
                db.load_system_fonts();
            }
            Arc::new(db)
        })
        .clone()
}

fn render_text(text: &str, px: f32, color: u32) -> Option<Pixmap> {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let width = px * (text.chars().count() as f32 + 2.0);
    let height = (px * 1.5).ceil();
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='{height}'>\
         <text x='0' y='{}' font-family='DejaVu Sans, sans-serif' font-size='{px}' \
         fill='#{color:06x}' xml:space='preserve'>{escaped}</text></svg>",
        px * 1.1
    );
    let options = usvg::Options {
        fontdb: fonts(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(&svg, &options).ok()?;
    let right = tree.root().abs_bounding_box().right();
    let mut pixmap = Pixmap::new((right.ceil() as u32 + 1).max(1), height as u32)?;
    resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
    Some(pixmap)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Icon {
    Crop,
    RotateLeft,
    RotateRight,
    FlipH,
    FlipV,
    Adjust,
    Brightness,
    Contrast,
    Saturation,
    Resize,
    Cutout,
    Export,
    Compare,
    Revert,
    Lock,
    Chevron,
    Box,
    Checked,
}

/// Builds icon paths on a 16 × 16 grid, snapping straight segments to device pixels.
struct Pen {
    stroke: PathBuilder,
    fill: PathBuilder,
    origin: (f32, f32),
    scale: f32,
    half: f32,
}
impl Pen {
    fn at(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.origin.0 + x * self.scale,
            self.origin.1 + y * self.scale,
        )
    }
    fn snap(&self, v: f32) -> f32 {
        (v - self.half).round() + self.half
    }
    fn line(&mut self, points: &[(f32, f32)], close: bool) {
        for (index, &(x, y)) in points.iter().enumerate() {
            let (x, y) = self.at(x, y);
            let (x, y) = (self.snap(x), self.snap(y));
            if index == 0 {
                self.stroke.move_to(x, y);
            } else {
                self.stroke.line_to(x, y);
            }
        }
        if close {
            self.stroke.close();
        }
    }
    /// Continues the stroke with an arc around `(cx, cy)` from angle `a0` to `a1` in degrees,
    /// clockwise for increasing angles, starting a new subpath when `start` is set.
    fn arc(&mut self, (cx, cy): (f32, f32), r: f32, (a0, a1): (f32, f32), start: bool) {
        {
            let center = self.at(cx, cy);
            arc(&mut self.stroke, center, r * self.scale, (a0, a1), start);
        }
    }
    fn circle(&mut self, (cx, cy): (f32, f32), r: f32, filled: bool) {
        let (x, y) = self.at(cx, cy);
        let path = if filled {
            &mut self.fill
        } else {
            &mut self.stroke
        };
        path.push_circle(x, y, r * self.scale);
    }
    fn rect(&mut self, (x, y, w, h): Rect, r: f32, filled: bool) {
        let (x, y) = self.at(x, y);
        let (x, y) = if filled {
            (x, y)
        } else {
            (self.snap(x), self.snap(y))
        };
        let rect = (x, y, w * self.scale, h * self.scale);
        if let Some(path) = rounded(rect, r * self.scale, 1.0) {
            let target = if filled {
                &mut self.fill
            } else {
                &mut self.stroke
            };
            target.push_path(&path);
        }
    }
}

/// Appends an arc made of cubic segments of at most a quarter turn.
fn arc(path: &mut PathBuilder, (cx, cy): (f32, f32), r: f32, (a0, a1): (f32, f32), start: bool) {
    let segments = ((a1 - a0).abs() / 90.0).ceil().max(1.0) as usize;
    let step = (a1 - a0) / segments as f32;
    let point = |a: f32| {
        let (sin, cos) = a.to_radians().sin_cos();
        (cx + r * cos, cy + r * sin)
    };
    let (x, y) = point(a0);
    if start {
        path.move_to(x, y);
    } else {
        path.line_to(x, y);
    }
    let k = 4.0 / 3.0 * (step.to_radians() / 4.0).tan() * r;
    for index in 0..segments {
        let (t0, t1) = (a0 + step * index as f32, a0 + step * (index + 1) as f32);
        let (p0, p3) = (point(t0), point(t1));
        let (s0, c0) = t0.to_radians().sin_cos();
        let (s1, c1) = t1.to_radians().sin_cos();
        path.cubic_to(
            p0.0 - k * s0,
            p0.1 + k * c0,
            p3.0 + k * s1,
            p3.1 - k * c1,
            p3.0,
            p3.1,
        );
    }
}

/// Draws `icon` with its 16 × 16 box at logical `(x, y)`.
fn icon(
    canvas: &mut PixmapMut,
    icon: Icon,
    (x, y): (f32, f32),
    color: u32,
    alpha: f32,
    scale: f32,
) {
    let width = if scale >= 2.0 { 1.5 } else { 1.25 } * scale;
    let mut pen = Pen {
        stroke: PathBuilder::new(),
        fill: PathBuilder::new(),
        origin: ((x * scale).round(), (y * scale).round()),
        scale,
        half: width / 2.0,
    };
    let mut overlay = None;
    match icon {
        Icon::Crop => {
            pen.line(&[(4.5, 1.5), (4.5, 11.5), (14.5, 11.5)], false);
            pen.line(&[(1.5, 4.5), (11.5, 4.5), (11.5, 14.5)], false);
        }
        Icon::RotateLeft => {
            pen.arc((8.0, 9.0), 5.0, (-90.0, 180.0), true);
            pen.line(&[(8.5, 1.75), (6.25, 4.0), (8.5, 6.25)], false);
        }
        Icon::RotateRight => {
            pen.arc((8.0, 9.0), 5.0, (-90.0, -360.0), true);
            pen.line(&[(7.5, 1.75), (9.75, 4.0), (7.5, 6.25)], false);
        }
        Icon::FlipH | Icon::FlipV => {
            // Two triangles point away from a dashed mirror axis, the original one filled.
            let t = |(a, b): (f32, f32)| if icon == Icon::FlipH { (a, b) } else { (b, a) };
            let original = [(6.0, 3.5), (6.0, 12.5), (1.5, 8.0)].map(t);
            pen.line(&original, true);
            pen.line(&[(10.0, 3.5), (10.0, 12.5), (14.5, 8.0)].map(t), true);
            for (a, b) in [(1.0, 2.5), (6.5, 9.5), (13.5, 15.0)] {
                pen.line(&[(8.0, a), (8.0, b)].map(t), false);
            }
            let mut fill = PathBuilder::new();
            for (index, &(px, py)) in original.iter().enumerate() {
                let (px, py) = pen.at(px, py);
                if index == 0 {
                    fill.move_to(px, py);
                } else {
                    fill.line_to(px, py);
                }
            }
            fill.close();
            if let Some(path) = fill.finish() {
                pen.fill.push_path(&path);
            }
        }
        Icon::Adjust => {
            for (row, knob) in [(3.5, 10.5), (8.0, 5.5), (12.5, 9.0)] {
                pen.line(&[(1.5, row), (14.5, row)], false);
                pen.circle((knob, row), 2.0, true);
            }
        }
        Icon::Brightness => {
            pen.circle((8.0, 8.0), 3.0, false);
            for ray in 0..8 {
                let (sin, cos) = (ray as f32 * 45.0).to_radians().sin_cos();
                let (a, b) = (
                    pen.at(8.0 + 5.25 * cos, 8.0 + 5.25 * sin),
                    pen.at(8.0 + 7.0 * cos, 8.0 + 7.0 * sin),
                );
                pen.stroke.move_to(a.0, a.1);
                pen.stroke.line_to(b.0, b.1);
            }
        }
        Icon::Contrast => {
            pen.circle((8.0, 8.0), 6.25, false);
            {
                let center = pen.at(8.0, 8.0);
                arc(&mut pen.fill, center, 6.25 * scale, (-90.0, 90.0), true);
            }
            pen.fill.close();
        }
        Icon::Saturation => {
            let (top, left, right) = (pen.at(8.0, 1.75), pen.at(3.25, 10.25), pen.at(12.75, 10.25));
            let at = |x, y| pen.at(x, y);
            let (c1, c2) = (at(6.0, 4.5), at(3.25, 7.75));
            let (c3, c4) = (at(12.75, 7.75), at(10.0, 4.5));
            pen.stroke.move_to(top.0, top.1);
            pen.stroke.cubic_to(c1.0, c1.1, c2.0, c2.1, left.0, left.1);
            {
                let center = pen.at(8.0, 10.25);
                arc(&mut pen.stroke, center, 4.75 * scale, (180.0, 0.0), false);
            }
            pen.stroke.line_to(right.0, right.1);
            pen.stroke.cubic_to(c3.0, c3.1, c4.0, c4.1, top.0, top.1);
            pen.stroke.close();
        }
        Icon::Resize => {
            let (a, b) = (pen.at(3.5, 12.5), pen.at(12.5, 3.5));
            pen.stroke.move_to(a.0, a.1);
            pen.stroke.line_to(b.0, b.1);
            pen.line(&[(3.5, 8.5), (3.5, 12.5), (7.5, 12.5)], false);
            pen.line(&[(8.5, 3.5), (12.5, 3.5), (12.5, 7.5)], false);
        }
        Icon::Cutout => {
            pen.circle((4.5, 11.75), 2.25, false);
            pen.circle((11.5, 11.75), 2.25, false);
            for (from, to) in [((5.9, 10.0), (12.0, 1.75)), ((10.1, 10.0), (4.0, 1.75))] {
                let (a, b) = (pen.at(from.0, from.1), pen.at(to.0, to.1));
                pen.stroke.move_to(a.0, a.1);
                pen.stroke.line_to(b.0, b.1);
            }
        }
        Icon::Export => {
            pen.line(&[(2.5, 9.5), (2.5, 13.5), (13.5, 13.5), (13.5, 9.5)], false);
            pen.line(&[(8.0, 2.0), (8.0, 10.0)], false);
            pen.line(&[(5.0, 5.0), (8.0, 2.0), (11.0, 5.0)], false);
        }
        Icon::Compare => {
            pen.rect((2.0, 2.5, 12.0, 11.0), 2.0, false);
            pen.line(&[(8.0, 1.0), (8.0, 15.0)], false);
            pen.rect((2.5, 3.0, 5.5, 10.0), 1.5, true);
        }
        // A nearly closed loop with a dot at its center, unlike the quarter-open rotate arrows.
        Icon::Revert => {
            pen.arc((8.0, 8.75), 5.5, (-90.0, 225.0), true);
            pen.line(&[(8.75, 1.0), (6.5, 3.25), (8.75, 5.5)], false);
            pen.circle((8.0, 8.75), 1.25, true);
        }
        Icon::Lock => {
            pen.rect((3.0, 7.5, 10.0, 7.0), 1.5, false);
            let (left, right) = (pen.at(5.5, 7.5), pen.at(10.5, 7.5));
            pen.stroke.move_to(left.0, left.1);
            {
                let center = pen.at(8.0, 5.5);
                arc(&mut pen.stroke, center, 2.5 * scale, (180.0, 360.0), false);
            }
            pen.stroke.line_to(right.0, right.1);
        }
        Icon::Chevron => pen.line(&[(4.5, 6.25), (8.0, 9.75), (11.5, 6.25)], false),
        Icon::Box => pen.rect((2.5, 2.5, 11.0, 11.0), 2.5, false),
        Icon::Checked => {
            pen.rect((2.0, 2.0, 12.0, 12.0), 3.0, true);
            let mut check = PathBuilder::new();
            for (index, (px, py)) in [(5.0, 8.25), (7.25, 10.5), (11.0, 5.75)]
                .into_iter()
                .enumerate()
            {
                let (px, py) = pen.at(px, py);
                if index == 0 {
                    check.move_to(px, py);
                } else {
                    check.line_to(px, py);
                }
            }
            overlay = check.finish();
        }
    }
    let paint = rgba(color, alpha);
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    if let Some(path) = pen.stroke.finish() {
        canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
    if let Some(path) = pen.fill.finish() {
        canvas.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    if let Some(path) = overlay {
        canvas.stroke_path(
            &path,
            &rgba(DARK, 1.0),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    Selected,
    Accent,
    Strong,
    Danger,
}
#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}
enum Look {
    /// The card itself, which only takes clicks.
    Card,
    Text {
        text: String,
        size: f32,
        opacity: f32,
        align: Align,
    },
    Button {
        label: Option<String>,
        icon: Option<Icon>,
        style: Style,
        /// Puts the icon above the label, as on tabs.
        stacked: bool,
        /// Marks a modified parameter with an accent icon.
        marked: bool,
        /// Marks a tab with an accent dot.
        dot: bool,
        chevron: bool,
    },
    Check {
        label: String,
        on: bool,
    },
    Ruler {
        fraction: f32,
        detent: f32,
    },
    Progress(Option<f32>),
    /// The background of a segmented control.
    Group,
    /// The sliding background of the selected tab.
    Indicator,
    Popover,
}
pub(super) struct Widget {
    pub(super) rect: Rect,
    pub(super) control: Option<Control>,
    enabled: bool,
    look: Look,
}

struct Layout<'a> {
    widgets: Vec<Widget>,
    labels: &'a mut Labels,
    scale: f32,
    width: f32,
}
impl Layout<'_> {
    fn push(&mut self, rect: Rect, control: Option<Control>, enabled: bool, look: Look) {
        self.widgets.push(Widget {
            rect,
            control,
            enabled,
            look,
        });
    }
    fn text(&mut self, rect: Rect, text: impl Into<String>, opacity: f32, align: Align) {
        let look = Look::Text {
            text: text.into(),
            size: FONT,
            opacity,
            align,
        };
        self.push(rect, None, true, look);
    }
    /// The width of a button with `label` and `icon`.
    fn measure(&mut self, label: Option<&str>, icon: bool, chevron: bool) -> f32 {
        let text = label.map_or(0.0, |l| self.labels.width(l, FONT, self.scale));
        let icons = f32::from(u8::from(icon) + u8::from(chevron)) * 16.0;
        let gaps = if label.is_some() {
            f32::from(u8::from(icon) + u8::from(chevron)) * 6.0
        } else {
            0.0
        };
        if label.is_none() && !chevron {
            ICON_W
        } else {
            (text + icons + gaps + 2.0 * 8.0).ceil()
        }
    }
    /// Places buttons in tier 2 from `x` toward the right, or toward the left from `x` when
    /// `leftward` is set.
    fn row(&mut self, items: Vec<Item>, mut x: f32, leftward: bool) {
        let (y, h) = (T2.0 + 1.0, T2.1 - 2.0);
        let items: Vec<_> = items
            .into_iter()
            .map(|item| {
                let width = item.width.unwrap_or_else(|| {
                    if let Look::Button {
                        label,
                        icon,
                        chevron,
                        ..
                    } = &item.look
                    {
                        let label = label.clone();
                        self.measure(label.as_deref(), icon.is_some(), *chevron)
                    } else {
                        ICON_W
                    }
                });
                (width, item)
            })
            .collect();
        let order: Vec<_> = if leftward {
            items.into_iter().rev().collect()
        } else {
            items
        };
        for (width, item) in order {
            if leftward {
                x -= width;
            }
            let rect = (x, y, width, h);
            if let Some(group) = item.group {
                self.push((x, y, group, h), None, true, Look::Group);
            }
            self.push(rect, item.control, item.enabled, item.look);
            x = if leftward {
                x - item.gap
            } else {
                x + width + item.gap
            };
        }
    }
    /// Tier 1: a label, a ruler or progress bar and a right-aligned readout.
    fn tier1(
        &mut self,
        label: &str,
        control: Option<Control>,
        enabled: bool,
        look: Look,
        readout: &str,
    ) {
        let (y, h) = T1;
        let opacity = if enabled { SECONDARY } else { DISABLED };
        self.text((PAD, y, LABEL_W, h), label, SECONDARY, Align::Left);
        let slider = (
            PAD + LABEL_W,
            y,
            self.width - 2.0 * PAD - LABEL_W - 8.0 - READOUT_W,
            h,
        );
        self.push(slider, control, enabled, look);
        let readout_rect = (self.width - PAD - READOUT_W, y, READOUT_W, h);
        self.text(
            readout_rect,
            readout,
            if enabled { 1.0 } else { opacity },
            Align::Right,
        );
    }
}
struct Item {
    width: Option<f32>,
    control: Option<Control>,
    enabled: bool,
    look: Look,
    gap: f32,
    /// Draws a segmented control background this wide from the item.
    group: Option<f32>,
}
fn button(label: Option<&str>, icon: Option<Icon>, control: Control, style: Style) -> Item {
    Item {
        width: None,
        control: Some(control),
        enabled: true,
        look: Look::Button {
            label: label.map(str::to_owned),
            icon,
            style,
            stacked: false,
            marked: false,
            dot: false,
            chevron: false,
        },
        gap: 4.0,
        group: None,
    }
}
impl Item {
    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }
    fn marked(mut self, on: bool) -> Self {
        if let Look::Button { marked, .. } = &mut self.look {
            *marked = on;
        }
        self
    }
}
fn selected(on: bool) -> Style {
    if on { Style::Selected } else { Style::Plain }
}

/// Formats `value` with a typographic minus sign.
fn signed(value: f64, decimals: usize) -> String {
    let text = format!("{:.*}", decimals, value.abs());
    if text.trim_start_matches(['0', '.']).is_empty() {
        text
    } else if value < 0.0 {
        format!("\u{2212}{text}")
    } else {
        format!("+{text}")
    }
}
pub(super) fn degrees(value: f64) -> String {
    format!("{}°", signed(value, 1))
}

fn ruler(editor: &Editor, slider: Slider) -> Look {
    Look::Ruler {
        fraction: slider.fraction(editor.value(slider)),
        detent: slider.fraction(slider.origin()),
    }
}

fn adjust(layout: &mut Layout, editor: &Editor) {
    const TONES: [(&str, Icon); 3] = [
        ("Brightness", Icon::Brightness),
        ("Contrast", Icon::Contrast),
        ("Saturation", Icon::Saturation),
    ];
    let value = editor.value(Slider::Tone);
    let look = ruler(editor, Slider::Tone);
    let control = Some(Control::Slider(Slider::Tone));
    layout.tier1("Amount", control, true, look, &signed(value, 0));
    let mut state = editor.history.current;
    let chips = (0..3)
        .map(|i| {
            let (label, icon) = TONES[i];
            let on = *tone(&mut state, i) != 0;
            button(
                Some(label),
                Some(icon),
                Control::Param(i),
                selected(editor.tone == i),
            )
            .marked(on)
        })
        .collect();
    layout.row(chips, PAD, false);
}

fn crop(layout: &mut Layout, editor: &Editor) {
    let value = editor.value(Slider::Straighten);
    let look = ruler(editor, Slider::Straighten);
    let control = Some(Control::Slider(Slider::Straighten));
    layout.tier1("Straighten", control, true, look, &degrees(value));
    let tools = vec![
        button(
            None,
            Some(Icon::RotateLeft),
            Control::Turn(false),
            Style::Plain,
        ),
        button(
            None,
            Some(Icon::RotateRight),
            Control::Turn(true),
            Style::Plain,
        ),
        button(None, Some(Icon::FlipH), Control::FlipH, Style::Plain),
        button(None, Some(Icon::FlipV), Control::FlipV, Style::Plain),
    ];
    layout.row(tools, PAD, false);
    let aspects = ASPECTS
        .iter()
        .map(|&(aspect, label)| {
            button(
                Some(label),
                None,
                Control::Aspect(aspect),
                selected(editor.aspect == aspect),
            )
            .gap(2.0)
        })
        .collect();
    layout.row(aspects, layout.width - PAD, true);
}

fn resize(layout: &mut Layout, editor: &Editor) {
    let percent = editor.value(Slider::Scale);
    let look = ruler(editor, Slider::Scale);
    let control = Some(Control::Slider(Slider::Scale));
    layout.tier1("Scale", control, true, look, &format!("{percent:.0}%"));
    let presets = PRESETS
        .iter()
        .map(|&preset| {
            let on = (percent - f64::from(preset)).abs() < 0.5;
            button(
                Some(&format!("{preset}%")),
                None,
                Control::Preset(preset),
                selected(on),
            )
            .gap(2.0)
        })
        .collect();
    layout.row(presets, PAD, false);
    let (w, h) = editor.live().output(editor.size);
    let readout = (layout.width - PAD - 104.0, T2.0, 104.0, T2.1);
    layout.text(readout, format!("{w} × {h}"), SECONDARY, Align::Right);
    let item = button(None, Some(Icon::Lock), Control::Lock, selected(editor.lock));
    layout.row(vec![item], readout.0 - 8.0, true);
}

fn cutout(layout: &mut Layout, editor: &Editor) {
    let (y, h) = T1;
    let slot = (PAD + LABEL_W, y, layout.width - 2.0 * PAD - LABEL_W, h);
    if editor.confirm {
        let size = cutout::BYTES / 1_000_000;
        layout.text((PAD, y, LABEL_W, h), "Model", SECONDARY, Align::Left);
        let text = format!("Download RMBG-1.4 ({size} MB) once for offline cutout");
        layout.text(slot, text, 1.0, Align::Left);
        let items = vec![
            button(Some("Download"), None, Control::Download, Style::Accent),
            button(Some("Cancel"), None, Control::Cancel, Style::Plain),
        ];
        layout.row(items, PAD, false);
        return;
    }
    let removed = editor.history.current.cutout.is_some();
    let (status, progress, readout) = match editor.cut_status() {
        Some((_, Some(p))) => ("Downloading", Some(p), format!("{:.0}%", p * 100.0)),
        Some((_, None)) => ("Removing", None, String::new()),
        None if removed => ("Removed", Some(1.0), "100%".into()),
        None => ("Ready", Some(0.0), String::new()),
    };
    layout.tier1(status, None, true, Look::Progress(progress), &readout);
    let action = if removed {
        "Restore background"
    } else {
        "Remove background"
    };
    let busy = editor.cutting.is_some();
    let item = button(
        Some(action),
        Some(Icon::Cutout),
        Control::Cutout,
        Style::Strong,
    );
    layout.row(vec![item.enabled(!busy)], PAD, false);
    let hint = match (removed, editor.history.current.crop) {
        (true, _) => "Only the cropped area was kept",
        (false, Some(_)) => "Only the cropped area is used",
        (false, None) => "Crop first to isolate one subject",
    };
    let rect = (layout.width / 2.0, T2.0, layout.width / 2.0 - PAD, T2.1);
    layout.text(rect, hint, SECONDARY, Align::Right);
}

fn format_name(editor: &Editor) -> &'static str {
    FORMATS
        .iter()
        .find(|(f, _)| *f == editor.export.format)
        .map_or("Same", |(_, label)| label)
}

fn export(layout: &mut Layout, editor: &Editor) {
    if editor.menu {
        // The popover follows the card gutter and ends well above the tab bar divider.
        let (x, y, w) = (PAD, 2.0, layout.width - 2.0 * PAD);
        layout.push((x, y, w, 64.0), None, true, Look::Popover);
        let width = ((w - 2.0 * 4.0 - 5.0 * 4.0) / 6.0).floor();
        for (index, &(format, label)) in FORMATS.iter().enumerate() {
            let (column, row) = ((index % 6) as f32, (index / 6) as f32);
            let rect = (
                x + 4.0 + column * (width + 4.0),
                y + 4.0 + row * 30.0,
                width,
                26.0,
            );
            let look = Look::Button {
                label: Some(label.into()),
                icon: None,
                style: selected(editor.export.format == format),
                stacked: false,
                marked: false,
                dot: false,
                chevron: false,
            };
            layout.push(rect, Some(Control::Format(format)), true, look);
        }
    } else {
        let lossy = editor.lossy();
        let settings = editor.export;
        let enabled = editor.slider_enabled(Slider::Quality);
        let (y, h) = T1;
        let estimate_w = 168.0;
        let estimate = (layout.width - PAD - estimate_w, y, estimate_w, h);
        let readout = (estimate.0 - 8.0 - 32.0, y, 32.0, h);
        let slider = (PAD + LABEL_W, y, readout.0 - 8.0 - PAD - LABEL_W, h);
        layout.text((PAD, y, LABEL_W, h), "Quality", SECONDARY, Align::Left);
        layout.push(
            slider,
            Some(Control::Slider(Slider::Quality)),
            enabled,
            ruler(editor, Slider::Quality),
        );
        let opacity = if enabled { 1.0 } else { DISABLED };
        layout.text(readout, settings.quality.to_string(), opacity, Align::Right);
        layout.text(estimate, editor.estimate_text(), SECONDARY, Align::Right);
        let menu = Item {
            look: Look::Button {
                label: Some(format_name(editor).into()),
                icon: None,
                style: Style::Plain,
                stacked: false,
                marked: false,
                dot: false,
                chevron: true,
            },
            ..button(None, None, Control::Menu, Style::Plain)
        }
        .gap(6.0);
        let choice = lossy == Lossy::Choice;
        let lossless_on = lossy == Lossy::Never || (choice && !settings.lossy);
        let lossless = button(
            Some("Lossless"),
            None,
            Control::Lossy(false),
            selected(lossless_on),
        );
        let lossy_on = lossy == Lossy::Always || (choice && settings.lossy);
        let lossy_item = button(
            Some("Lossy"),
            None,
            Control::Lossy(true),
            selected(lossy_on),
        );
        let (a, b) = (
            layout.measure(Some("Lossless"), false, false),
            layout.measure(Some("Lossy"), false, false),
        );
        let lossless = Item {
            width: Some(a),
            group: Some(a + b),
            gap: 0.0,
            ..lossless.enabled(choice)
        };
        let lossy_item = Item {
            width: Some(b),
            gap: 10.0,
            ..lossy_item.enabled(choice)
        };
        let check_w = layout.labels.width("Metadata", FONT, layout.scale) + 24.0;
        let check = Item {
            width: Some(check_w.ceil()),
            control: Some(Control::Keep),
            enabled: true,
            look: Look::Check {
                label: "Metadata".into(),
                on: settings.keep,
            },
            gap: 4.0,
            group: None,
        };
        layout.row(vec![menu, lossless, lossy_item, check], PAD, false);
        let mut right = vec![];
        if let Some(enabled) = editor.can_overwrite() {
            let armed = editor.armed.is_some();
            let (label, style) = if armed {
                ("Overwrite?", Style::Danger)
            } else {
                ("Overwrite", Style::Plain)
            };
            right.push(button(Some(label), None, Control::Overwrite, style).enabled(enabled));
        }
        right.push(button(Some("Save"), None, Control::Save, Style::Accent));
        layout.row(right, layout.width - PAD, true);
    }
}

/// Lays out the dock card of `editor` at a logical `width`, with rectangles relative to the card.
pub(super) fn layout(editor: &Editor, labels: &mut Labels, scale: f32, width: f32) -> Vec<Widget> {
    let mut layout = Layout {
        widgets: vec![],
        labels,
        scale,
        width,
    };
    layout.push((0.0, 0.0, width, CARD_H as f32), None, true, Look::Card);
    match editor.tool {
        Tool::Adjust => adjust(&mut layout, editor),
        Tool::Crop => crop(&mut layout, editor),
        Tool::Resize => resize(&mut layout, editor),
        Tool::Cutout => cutout(&mut layout, editor),
        Tool::Export => export(&mut layout, editor),
    }
    const TABS: [(Tool, &str, Icon); 5] = [
        (Tool::Adjust, "Adjust", Icon::Adjust),
        (Tool::Crop, "Crop", Icon::Crop),
        (Tool::Resize, "Resize", Icon::Resize),
        (Tool::Cutout, "Cutout", Icon::Cutout),
        (Tool::Export, "Export", Icon::Export),
    ];
    let (y, h) = T3;
    let done_w = layout.measure(Some("Done"), false, false) + 8.0;
    // Revert and compare on the left balance Done on the right around the centered tabs.
    let done = (width - PAD - done_w, y + 6.0, done_w, 28.0);
    let revert = (PAD, y + 6.0, ICON_W, 28.0);
    let compare = (PAD + ICON_W + 4.0, y + 6.0, ICON_W, 28.0);
    let tabs_w = TAB_W * TABS.len() as f32;
    let left = ((width - tabs_w) / 2.0)
        .min(done.0 - 8.0 - tabs_w)
        .max(compare.0 + ICON_W + 8.0)
        .round();
    let index = |tool: Tool| TABS.iter().position(|t| t.0 == tool).unwrap_or(0) as f32;
    let mut slot = index(editor.tool);
    if let Some((anim, from)) = editor.slide {
        let from = index(from);
        slot = from + (slot - from) * anim.eased() as f32;
    }
    let indicator = (left + slot * TAB_W + 2.0, y + 1.0, TAB_W - 4.0, h - 2.0);
    layout.push(indicator, None, true, Look::Indicator);
    let state = editor.history.current;
    for (i, &(tool, label, icon)) in TABS.iter().enumerate() {
        let dot = match tool {
            Tool::Adjust => (state.brightness, state.contrast, state.saturation) != (0, 0, 0),
            Tool::Crop => state.crop.is_some() || state.rotate != 0 || state.flip_h || state.flip_v,
            Tool::Resize => state.resize.is_some(),
            Tool::Cutout => state.cutout.is_some(),
            Tool::Export => editor.unsaved(),
        };
        let rect = (left + i as f32 * TAB_W, y, TAB_W, h);
        let look = Look::Button {
            label: Some(label.into()),
            icon: Some(icon),
            style: Style::Plain,
            stacked: true,
            marked: false,
            dot,
            chevron: false,
        };
        layout.push(rect, Some(Control::Tab(tool)), true, look);
    }
    let icon_button = |icon| Look::Button {
        label: None,
        icon: Some(icon),
        style: Style::Plain,
        stacked: false,
        marked: false,
        dot: false,
        chevron: false,
    };
    layout.push(
        revert,
        Some(Control::Revert),
        editor.revertable(),
        icon_button(Icon::Revert),
    );
    layout.push(
        compare,
        Some(Control::Compare),
        true,
        icon_button(Icon::Compare),
    );
    let look = Look::Button {
        label: Some("Done".into()),
        icon: None,
        style: Style::Strong,
        stacked: false,
        marked: false,
        dot: false,
        chevron: false,
    };
    layout.push(done, Some(Control::Done), true, look);
    layout.widgets
}

/// The tooltip of `control`, with its shortcut.
fn tip(control: Control, editor: &Editor) -> Option<String> {
    Some(
        match control {
            Control::Tab(Tool::Adjust) => "Adjust (T)",
            Control::Tab(Tool::Crop) => "Crop and rotate (C)",
            Control::Tab(Tool::Resize) => "Resize (S)",
            Control::Tab(Tool::Cutout) => "Cutout (B)",
            Control::Tab(Tool::Export) => "Export (X)",
            Control::Turn(false) => "Rotate left (Shift+R)",
            Control::Turn(true) => "Rotate right (R)",
            Control::FlipH => "Flip horizontally (H)",
            Control::FlipV => "Flip vertically (V)",
            Control::Lock if editor.lock => "Unlock aspect ratio",
            Control::Lock => "Lock aspect ratio",
            Control::Menu => "Choose format, scroll to cycle",
            Control::Save => "Save a copy (Ctrl+S)",
            Control::Overwrite => "Replace the file (Ctrl+Shift+S)",
            Control::Revert => "Revert all edits",
            Control::Compare => "Hold to compare (Space)",
            Control::Done => "Leave editing (E)",
            Control::Param(_) => "Switch adjustment (↑ ↓)",
            _ => return None,
        }
        .into(),
    )
}

pub(super) enum Hit {
    None,
    Panel,
    Control(Control, Rect),
    Disabled(Control),
}
pub(super) fn hit(widgets: &[Widget], point: (f32, f32)) -> Hit {
    let mut hit = Hit::None;
    for widget in widgets.iter().filter(|w| contains(w.rect, point)) {
        hit = match widget.control {
            Some(control) if widget.enabled => Hit::Control(control, widget.rect),
            Some(control) => Hit::Disabled(control),
            None => Hit::Panel,
        };
    }
    hit
}

/// Which crop handle `point` grabs: edges as -1 or 1 per axis, `(0, 0)` inside and `None` outside.
pub(super) fn crop_handle(rect: Rect, point: (f32, f32)) -> Option<(i8, i8)> {
    let (x, y, w, h) = rect;
    let edge = |p: f32, start: f32, size: f32| {
        // Inside a small box the edges leave its middle third for moving it.
        let inner = GRAB.min(size / 3.0);
        let reach = |depth: f32| (-GRAB..=inner).contains(&depth);
        let (near, far) = (p - start, start + size - p);
        if reach(near) && (!reach(far) || near <= far) {
            -1
        } else if reach(far) {
            1
        } else {
            0
        }
    };
    let grown = (x - GRAB, y - GRAB, w + 2.0 * GRAB, h + 2.0 * GRAB);
    contains(grown, point).then(|| (edge(point.0, x, w), edge(point.1, y, h)))
}

fn rgba(rgb: u32, alpha: f32) -> Paint<'static> {
    let mut paint = Paint::default();
    let [_, r, g, b] = rgb.to_be_bytes();
    paint.set_color(Color::from_rgba8(
        r,
        g,
        b,
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    ));
    paint
}
fn white(alpha: f32) -> Paint<'static> {
    rgba(0xFFFFFF, alpha)
}
fn black(alpha: f32) -> Paint<'static> {
    rgba(0, alpha)
}
fn sk_rect((x, y, w, h): Rect, scale: f32) -> Option<SkRect> {
    SkRect::from_xywh(x * scale, y * scale, w * scale, h * scale)
}
fn square(canvas: &mut PixmapMut, rect: Rect, paint: &Paint, scale: f32) {
    if let Some(rect) = sk_rect(rect, scale) {
        canvas.fill_rect(rect, paint, Transform::identity(), None);
    }
}
fn rounded((x, y, w, h): Rect, radius: f32, scale: f32) -> Option<Path> {
    let (x, y, w, h, r) = (x * scale, y * scale, w * scale, h * scale, radius * scale);
    let r = r.min(w / 2.0).min(h / 2.0);
    // Cubic Bézier circle approximation constant.
    let k = r * 0.447_715;
    let mut path = PathBuilder::new();
    path.move_to(x + r, y);
    path.line_to(x + w - r, y);
    path.cubic_to(x + w - k, y, x + w, y + k, x + w, y + r);
    path.line_to(x + w, y + h - r);
    path.cubic_to(x + w, y + h - k, x + w - k, y + h, x + w - r, y + h);
    path.line_to(x + r, y + h);
    path.cubic_to(x + k, y + h, x, y + h - k, x, y + h - r);
    path.line_to(x, y + r);
    path.cubic_to(x, y + k, x + k, y, x + r, y);
    path.close();
    path.finish()
}
fn fill(canvas: &mut PixmapMut, rect: Rect, radius: f32, paint: &Paint, scale: f32) {
    if let Some(path) = rounded(rect, radius, scale) {
        canvas.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}
/// Strokes a logical-pixel line along the inside of a rounded rectangle.
fn hairline(canvas: &mut PixmapMut, (x, y, w, h): Rect, radius: f32, paint: &Paint, scale: f32) {
    let inset = 0.5 / scale;
    let rect = (x + inset, y + inset, w - 2.0 * inset, h - 2.0 * inset);
    if let Some(path) = rounded(rect, radius, scale) {
        let stroke = Stroke {
            width: 1.0,
            ..Default::default()
        };
        canvas.stroke_path(&path, paint, &stroke, Transform::identity(), None);
    }
}
fn circle(canvas: &mut PixmapMut, (x, y): (f32, f32), radius: f32, paint: &Paint, scale: f32) {
    if let Some(path) = PathBuilder::from_circle(x * scale, y * scale, radius * scale) {
        canvas.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}
/// Draws `text` aligned in `rect`.
#[allow(clippy::too_many_arguments)]
fn label(
    canvas: &mut PixmapMut,
    labels: &mut Labels,
    text: &str,
    size: f32,
    color: u32,
    (rect, align): (Rect, Align),
    scale: f32,
    opacity: f32,
) {
    let Some(pixmap) = labels.get(text, size * scale, color) else {
        return;
    };
    let (x, y, w, h) = rect;
    let width = pixmap.width() as f32;
    let left = match align {
        Align::Left => x * scale,
        Align::Center => x * scale + (w * scale - width) / 2.0,
        Align::Right => (x + w) * scale - width,
    };
    let top = y * scale + (h * scale - pixmap.height() as f32) / 2.0;
    let paint = PixmapPaint {
        opacity,
        ..Default::default()
    };
    canvas.draw_pixmap(
        left.round() as i32,
        top.round() as i32,
        pixmap.as_ref(),
        &paint,
        Transform::identity(),
        None,
    );
}

/// What the pointer does to the dock while it is drawn.
pub(super) struct Pointer {
    pub(super) hover: Option<Control>,
    pub(super) pressed: Option<Control>,
    /// The slider being dragged.
    pub(super) dragging: Option<Slider>,
}

fn draw_ruler(
    canvas: &mut PixmapMut,
    (x, y, w, h): Rect,
    (fraction, detent): (f32, f32),
    state: (bool, bool, bool),
    scale: f32,
) {
    let (enabled, hovered, pressed) = state;
    let (left, right, middle) = (x + RULER_PAD, x + w - RULER_PAD, y + h / 2.0);
    let fraction = fraction.clamp(0.0, 1.0);
    let at_detent = (fraction - detent).abs() < 1e-4;
    let detent_tick = (detent * 40.0).round() as i32;
    let (low, high) = (fraction.min(detent), fraction.max(detent));
    for tick in 0..=40 {
        let f = tick as f32 / 40.0;
        let (length, alpha) = match tick {
            _ if tick == detent_tick => (12.0, 0.5),
            _ if tick % 10 == 0 => (8.0, 0.28),
            _ => (4.0, 0.16),
        };
        let active = enabled
            && ((tick == detent_tick && at_detent)
                || (!at_detent && f >= low - 1e-4 && f <= high + 1e-4));
        let paint = match (enabled, active) {
            (true, true) => rgba(ACCENT, 1.0),
            (true, false) => white(alpha),
            (false, _) => white(alpha * DISABLED / SECONDARY),
        };
        let tx = left + (right - left) * f;
        // Ticks sit on whole device pixels to stay crisp.
        let px = ((tx * scale).round() - (scale / 2.0).floor()) / scale;
        square(
            canvas,
            (px, middle - length / 2.0, 1.0, length),
            &paint,
            scale,
        );
    }
    let knob = (left + (right - left) * fraction, middle);
    let alpha = if enabled { 1.0 } else { DISABLED };
    if pressed {
        circle(canvas, knob, 11.0, &white(0.14), scale);
    }
    let radius = if (hovered || pressed) && enabled {
        8.0
    } else {
        7.0
    };
    circle(canvas, knob, radius + 0.75, &black(0.25 * alpha), scale);
    circle(canvas, knob, radius, &white(alpha), scale);
}

fn draw_widgets(
    canvas: &mut PixmapMut,
    widgets: &[Widget],
    pointer: &Pointer,
    labels: &mut Labels,
    scale: f32,
) {
    for widget in widgets {
        let rect @ (x, y, w, h) = widget.rect;
        let hovered = widget.enabled && pointer.hover.is_some() && pointer.hover == widget.control;
        let pressed = hovered && pointer.pressed == widget.control;
        let opacity = if widget.enabled { 1.0 } else { DISABLED };
        match &widget.look {
            Look::Card => {}
            Look::Text {
                text,
                size,
                opacity,
                align,
            } => label(
                canvas,
                labels,
                text,
                *size,
                TEXT,
                (rect, *align),
                scale,
                *opacity,
            ),
            Look::Button {
                label: text,
                icon: glyph,
                style,
                stacked,
                marked,
                dot,
                chevron,
            } => {
                let (fill_alpha, fill_color) = match style {
                    Style::Accent => (opacity, ACCENT),
                    Style::Selected => (if hovered { 0.20 } else { 0.16 }, 0xFFFFFF),
                    Style::Strong => (
                        if pressed {
                            0.24
                        } else if hovered {
                            0.20
                        } else {
                            0.16
                        } * opacity,
                        0xFFFFFF,
                    ),
                    Style::Danger => (
                        if pressed {
                            0.28
                        } else if hovered {
                            0.22
                        } else {
                            0.16
                        } * opacity,
                        DANGER,
                    ),
                    Style::Plain => (
                        if pressed {
                            0.14
                        } else if hovered {
                            0.08
                        } else {
                            0.0
                        },
                        0xFFFFFF,
                    ),
                };
                if fill_alpha > 0.0 {
                    let radius = if *stacked { 8.0 } else { 6.0 };
                    let rect = if *stacked {
                        (x + 2.0, y + 1.0, w - 4.0, h - 2.0)
                    } else {
                        rect
                    };
                    fill(canvas, rect, radius, &rgba(fill_color, fill_alpha), scale);
                    // The accent lightens on hover and darkens while pressed, staying opaque.
                    if *style == Style::Accent && hovered {
                        let shade = if pressed { black(0.14) } else { white(0.14) };
                        fill(canvas, rect, radius, &shade, scale);
                    }
                }
                let (color, text_opacity) = match style {
                    Style::Accent => (DARK, 1.0),
                    Style::Danger => (DANGER, opacity),
                    _ => (TEXT, opacity),
                };
                let icon_color = if *marked && widget.enabled {
                    ACCENT
                } else {
                    color
                };
                if *stacked {
                    let size = if let Some(glyph) = glyph {
                        icon(
                            canvas,
                            *glyph,
                            (x + (w - 16.0) / 2.0, y + 5.0),
                            icon_color,
                            text_opacity,
                            scale,
                        );
                        SMALL
                    } else {
                        FONT
                    };
                    if let Some(text) = text {
                        let row = (x, y + 23.0, w, 14.0);
                        label(
                            canvas,
                            labels,
                            text,
                            size,
                            color,
                            (row, Align::Center),
                            scale,
                            text_opacity,
                        );
                    }
                    if *dot {
                        circle(
                            canvas,
                            (x + w / 2.0 + 13.0, y + 4.0),
                            2.5,
                            &rgba(ACCENT, 1.0),
                            scale,
                        );
                    }
                } else {
                    let text_w = text
                        .as_deref()
                        .map_or(0.0, |t| labels.width(t, FONT, scale));
                    let mut content = text_w;
                    if glyph.is_some() {
                        content += 16.0 + if text.is_some() { 6.0 } else { 0.0 };
                    }
                    if *chevron {
                        content += 16.0 + 2.0;
                    }
                    let mut left = x + ((w - content) / 2.0).round();
                    if let Some(glyph) = glyph {
                        icon(
                            canvas,
                            *glyph,
                            (left, y + (h - 16.0) / 2.0),
                            icon_color,
                            text_opacity,
                            scale,
                        );
                        left += 22.0;
                    }
                    if let Some(text) = text {
                        let row = (left, y, text_w, h);
                        label(
                            canvas,
                            labels,
                            text,
                            FONT,
                            color,
                            (row, Align::Left),
                            scale,
                            text_opacity,
                        );
                        left += text_w + 2.0;
                    }
                    if *chevron {
                        icon(
                            canvas,
                            Icon::Chevron,
                            (left, y + (h - 16.0) / 2.0),
                            color,
                            SECONDARY * text_opacity,
                            scale,
                        );
                    }
                }
            }
            Look::Check { label: text, on } => {
                if hovered {
                    fill(
                        canvas,
                        (x - 5.0, y, w + 10.0, h),
                        6.0,
                        &white(if pressed { 0.14 } else { 0.08 }),
                        scale,
                    );
                }
                let glyph = if *on { Icon::Checked } else { Icon::Box };
                icon(
                    canvas,
                    glyph,
                    (x, y + (h - 16.0) / 2.0),
                    TEXT,
                    if *on { 1.0 } else { SECONDARY },
                    scale,
                );
                let row = (x + 22.0, y, w - 22.0, h);
                label(
                    canvas,
                    labels,
                    text,
                    FONT,
                    TEXT,
                    (row, Align::Left),
                    scale,
                    opacity,
                );
            }
            Look::Ruler { fraction, detent } => {
                let dragging = widget
                    .control
                    .is_some_and(|c| Some(c) == pointer.dragging.map(Control::Slider));
                draw_ruler(
                    canvas,
                    rect,
                    (*fraction, *detent),
                    (widget.enabled, hovered || dragging, dragging),
                    scale,
                );
            }
            Look::Progress(progress) => {
                let (left, right) = (x + RULER_PAD, x + w - RULER_PAD);
                let track = (left, y + h / 2.0 - 2.0, right - left, 4.0);
                fill(canvas, track, 2.0, &white(0.12), scale);
                let done = progress.unwrap_or(1.0).clamp(0.0, 1.0);
                let alpha = if progress.is_some() { 0.85 } else { 0.4 };
                let bar = (left, track.1, (right - left) * done, 4.0);
                if bar.2 > 0.0 {
                    fill(canvas, bar, 2.0, &white(alpha), scale);
                }
            }
            Look::Group => {
                fill(canvas, rect, 7.0, &white(0.05), scale);
                hairline(canvas, rect, 7.0, &white(0.08), scale);
            }
            Look::Indicator => fill(canvas, rect, 8.0, &white(0.16), scale),
            Look::Popover => {
                fill(canvas, (x, y + 2.0, w, h), 10.0, &black(0.35), scale);
                fill(canvas, rect, 10.0, &rgba(0x2E2E32, 1.0), scale);
                hairline(canvas, rect, 10.0, &white(0.10), scale);
            }
        }
    }
}

/// The card on its shadow, in a buffer with room for the shadow and the tooltip band.
fn background(width: i32, scale: f32) -> Option<Pixmap> {
    let (w, h) = ((width + 2 * SIDE) as f32, (BAND + CARD_H + BOTTOM) as f32);
    let mut pixmap = Pixmap::new((w * scale) as u32, (h * scale) as u32)?;
    let mut canvas = pixmap.as_mut();
    let card = (SIDE as f32, BAND as f32, width as f32, CARD_H as f32);
    // Eight widening layers soften the shadow, which sits lower than the card.
    for step in 0..8 {
        let grow = 1.5 * step as f32;
        let rect = (
            card.0 - grow,
            card.1 + 4.0 - grow * 0.5,
            card.2 + 2.0 * grow,
            card.3 + 1.5 * grow,
        );
        fill(
            &mut canvas,
            rect,
            12.0 + grow,
            &black(0.07 - 0.008 * step as f32),
            scale,
        );
    }
    let outer = (card.0 - 1.0, card.1 - 1.0, card.2 + 2.0, card.3 + 2.0);
    fill(&mut canvas, outer, 13.0, &black(0.55), scale);
    fill(&mut canvas, card, 12.0, &rgba(0x242427, 1.0), scale);
    hairline(&mut canvas, card, 12.0, &white(0.06), scale);
    square(
        &mut canvas,
        (card.0 + PAD, card.1 + RULE, card.2 - 2.0 * PAD, 1.0),
        &white(0.07),
        scale,
    );
    Some(pixmap)
}

fn draw_tip(
    canvas: &mut PixmapMut,
    labels: &mut Labels,
    text: &str,
    anchor: Rect,
    surface_w: f32,
    scale: f32,
) {
    let w = labels.width(text, SMALL + 0.5, scale) + 16.0;
    let center = anchor.0 + anchor.2 / 2.0;
    let x = (center - w / 2.0).clamp(4.0, surface_w - w - 4.0).round();
    let rect = (x, BAND as f32 - 26.0, w, 22.0);
    fill(
        canvas,
        (rect.0, rect.1 + 1.0, rect.2, rect.3),
        7.0,
        &black(0.3),
        scale,
    );
    fill(canvas, rect, 7.0, &rgba(0x111113, 0.94), scale);
    hairline(canvas, rect, 7.0, &white(0.10), scale);
    label(
        canvas,
        labels,
        text,
        SMALL + 0.5,
        TEXT,
        (rect, Align::Center),
        scale,
        1.0,
    );
}

/// Draws the whole dock surface of `editor`: shadow, card, controls and tooltip.
pub(super) fn draw_dock(
    canvas: &mut PixmapMut,
    background: &Pixmap,
    editor: &Editor,
    labels: &mut Labels,
    width: i32,
    scale: f32,
) {
    canvas.data_mut().copy_from_slice(background.data());
    let mut widgets = layout(editor, labels, scale, width as f32);
    for widget in &mut widgets {
        widget.rect.0 += SIDE as f32;
        widget.rect.1 += BAND as f32;
    }
    let pointer = Pointer {
        hover: editor.hover,
        pressed: editor.pressed,
        dragging: editor.dragging_slider(),
    };
    draw_widgets(canvas, &widgets, &pointer, labels, scale);
    if editor.tip
        && pointer.pressed.is_none()
        && pointer.dragging.is_none()
        && let Some(control) = editor.hover
        && let Some(text) = tip(control, editor)
        && let Some(widget) = widgets.iter().find(|w| w.control == Some(control))
    {
        draw_tip(
            canvas,
            labels,
            &text,
            widget.rect,
            (width + 2 * SIDE) as f32,
            scale,
        );
    }
}

/// The lines along the inside of `rect`.
fn outline((x, y, w, h): Rect) -> [Rect; 4] {
    [
        (x, y, w, 1.0),
        (x, y + h - 1.0, w, 1.0),
        (x, y, 1.0, h),
        (x + w - 1.0, y, 1.0, h),
    ]
}

/// What the crop overlay shows besides the box.
pub(super) struct CropView {
    pub(super) rect: Rect,
    pub(super) dragging: bool,
    pub(super) straightening: bool,
    pub(super) hover: Option<(i8, i8)>,
    /// The handle being dragged, with `None` for a new box.
    pub(super) grabbed: Option<Option<(i8, i8)>>,
    pub(super) size: (u32, u32),
    pub(super) angle: f64,
}

/// Dims the window outside the crop box and outlines the box with corner brackets and edge bars,
/// a thirds grid while dragging it and a fine grid while straightening.
fn draw_crop(
    canvas: &mut PixmapMut,
    labels: &mut Labels,
    window: (f32, f32),
    view: &CropView,
    scale: f32,
) {
    let (cw, ch) = window;
    let (x, y, w, h) = view.rect;
    let busy = view.dragging || view.straightening;
    let dim = black(if busy { 0.45 } else { 0.62 });
    let bands = [
        (0.0, 0.0, cw, y),
        (0.0, y + h, cw, ch - y - h),
        (0.0, y, x, h),
        (x + w, y, cw - x - w, h),
    ];
    for band in bands {
        square(canvas, band, &dim, scale);
    }
    let lines = if view.straightening {
        9
    } else if view.dragging {
        3
    } else {
        0
    };
    let mut grid = Vec::new();
    for line in 1..lines {
        let f = line as f32 / lines as f32;
        grid.push((x + w * f, y, 1.0, h));
        grid.push((x, y + h * f, w, 1.0));
    }
    let border = outline(view.rect);
    let arm = (w / 2.0).min(h / 2.0).min(18.0);
    let between = |x0: f32, x1: f32, y0: f32, y1: f32| {
        (x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
    };
    let active =
        |handle: (i8, i8)| view.hover == Some(handle) || view.grabbed == Some(Some(handle));
    let mut handles = Vec::with_capacity(12);
    for (fx, fy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let handle = (
            if fx == 0.0 { -1 } else { 1 },
            if fy == 0.0 { -1 } else { 1 },
        );
        let thick = if active(handle) { 4.0 } else { 3.0 };
        let (cx, cy) = (x + w * fx, y + h * fy);
        let (ix, iy) = (1.0 - 2.0 * fx, 1.0 - 2.0 * fy);
        handles.push(between(cx, cx + ix * arm, cy, cy + iy * thick));
        handles.push(between(cx, cx + ix * thick, cy, cy + iy * arm));
    }
    // Edge bars shrink to keep a gap from the brackets and vanish on tiny boxes.
    let bar = |side: f32| (side - 2.0 * arm - 2.0 * 6.0).min(22.0);
    let (across, upright) = (bar(w), bar(h));
    if across >= 6.0 {
        let left = x + (w - across) / 2.0;
        let (top, bottom) = (
            if active((0, -1)) { 4.0 } else { 3.0 },
            if active((0, 1)) { 4.0 } else { 3.0 },
        );
        handles.push((left, y, across, top));
        handles.push((left, y + h - bottom, across, bottom));
    }
    if upright >= 6.0 {
        let top = y + (h - upright) / 2.0;
        let (left, right) = (
            if active((-1, 0)) { 4.0 } else { 3.0 },
            if active((1, 0)) { 4.0 } else { 3.0 },
        );
        handles.push((x, top, left, upright));
        handles.push((x + w - right, top, right, upright));
    }
    // Dark halos keep the white lines readable on bright photos, while the grid only gets a
    // faint offset shadow so it does not tile the photo.
    for &(gx, gy, gw, gh) in &grid {
        square(canvas, (gx + 1.0, gy + 1.0, gw, gh), &black(0.18), scale);
    }
    halo(canvas, border.iter().chain(&handles), &black(0.7), scale);
    let grid_alpha = if view.straightening { 0.2 } else { 0.35 };
    for (rects, alpha) in [
        (&grid[..], grid_alpha),
        (&border[..], 0.9),
        (&handles[..], 1.0),
    ] {
        for &rect in rects {
            square(canvas, rect, &white(alpha), scale);
        }
    }
    if let Some(grabbed) = view.grabbed {
        let text = format!("{} × {}", view.size.0, view.size.1);
        let (hx, hy) = grabbed.filter(|&h| h != (0, 0)).unwrap_or((1, 1));
        let corner = (
            if hx < 0 { x } else { x + w },
            if hy < 0 { y } else { y + h },
        );
        // The pill sits just inside the grabbed corner, or beside it along an edge.
        let anchor = (
            corner.0 - f32::from(hx.signum()) * 14.0 + if hx == 0 { w / 2.0 } else { 0.0 },
            corner.1 - f32::from(hy.signum()) * 18.0 + if hy == 0 { h / 2.0 } else { 0.0 },
        );
        let align = (
            if hx < 0 {
                -1.0
            } else if hx > 0 {
                1.0
            } else {
                0.0
            },
            0.0,
        );
        pill(canvas, labels, &text, anchor, align, window, scale);
    }
    if view.straightening {
        let center = (x + w / 2.0, y + h / 2.0);
        pill(
            canvas,
            labels,
            &degrees(view.angle),
            center,
            (0.0, 0.0),
            window,
            scale,
        );
    }
}

/// Draws a dark pill with `text` near `anchor`, extending left of it for `align.0 > 0`, right
/// for `align.0 < 0` and centered otherwise, kept inside the window.
fn pill(
    canvas: &mut PixmapMut,
    labels: &mut Labels,
    text: &str,
    anchor: (f32, f32),
    align: (f32, f32),
    window: (f32, f32),
    scale: f32,
) {
    let w = labels.width(text, FONT, scale) + 20.0;
    let h = 24.0;
    let x = anchor.0 - w * (align.0 + 1.0) / 2.0;
    let y = anchor.1 - h * (align.1 + 1.0) / 2.0;
    let x = x.clamp(6.0, (window.0 - w - 6.0).max(6.0)).round();
    let y = y.clamp(6.0, (window.1 - h - 6.0).max(6.0)).round();
    let rect = (x, y, w, h);
    fill(canvas, rect, 12.0, &rgba(0x111113, 0.82), scale);
    hairline(canvas, rect, 12.0, &white(0.12), scale);
    label(
        canvas,
        labels,
        text,
        FONT,
        TEXT,
        (rect, Align::Center),
        scale,
        1.0,
    );
}

/// Outlines the stretched image with high-contrast square handles on its edges and corners,
/// kept inside the window.
fn draw_stretch(canvas: &mut PixmapMut, window: (f32, f32), rect: Rect, scale: f32) {
    const SIDE: f32 = 10.0;
    let (x, y, w, h) = rect;
    let border = outline(rect);
    halo(canvas, &border, &black(0.7), scale);
    for &line in &border {
        square(canvas, line, &white(0.9), scale);
    }
    for fy in [0.0, 0.5, 1.0] {
        for fx in [0.0, 0.5, 1.0] {
            if (fx, fy) != (0.5, 0.5) {
                let left = (x + w * fx - SIDE / 2.0).min(window.0 - SIDE).max(0.0);
                let top = (y + h * fy - SIDE / 2.0).min(window.1 - SIDE).max(0.0);
                let handle = (left, top, SIDE, SIDE);
                fill(
                    canvas,
                    (left - 1.0, top - 1.0, SIDE + 2.0, SIDE + 2.0),
                    3.0,
                    &black(0.75),
                    scale,
                );
                fill(canvas, handle, 2.0, &white(1.0), scale);
            }
        }
    }
}

/// Fills `rects` grown by a logical pixel, painting overlaps once.
fn halo<'a>(
    canvas: &mut PixmapMut,
    rects: impl IntoIterator<Item = &'a Rect>,
    paint: &Paint,
    scale: f32,
) {
    let mut path = PathBuilder::new();
    for &(x, y, w, h) in rects {
        if let Some(rect) = sk_rect((x - 1.0, y - 1.0, w + 2.0, h + 2.0), scale) {
            path.push_rect(rect);
        }
    }
    if let Some(path) = path.finish() {
        canvas.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}

/// Floats `text` over the top of the image, clear of the bottom crop and stretch handles.
fn draw_toast(
    canvas: &mut PixmapMut,
    labels: &mut Labels,
    text: &str,
    window: (f32, f32),
    scale: f32,
) {
    let w = (labels.width(text, FONT, scale) + 28.0).min(window.0 - 12.0);
    let h = 30.0;
    let rect = (((window.0 - w) / 2.0).round(), 14.0, w, h);
    fill(
        canvas,
        (rect.0, rect.1 + 2.0, w, h),
        10.0,
        &black(0.3),
        scale,
    );
    fill(canvas, rect, 10.0, &rgba(0x18181A, 0.9), scale);
    hairline(canvas, rect, 10.0, &white(0.10), scale);
    label(
        canvas,
        labels,
        text,
        FONT,
        TEXT,
        (rect, Align::Center),
        scale,
        1.0,
    );
}

/// Marks a buffer the compositor may still read, until it releases the buffer.
pub(super) type Busy = Arc<AtomicBool>;
/// Whether `buffer` belongs to an overlay cache rather than to its pin.
pub(super) fn pooled(buffer: &wl_buffer::WlBuffer) -> bool {
    buffer.data::<Busy>().is_some()
}
struct Slot {
    pixels: Pixels,
    buffer: wl_buffer::WlBuffer,
    busy: Busy,
}
/// Buffer size, where the frame goes and edit mode that a backdrop was drawn for.
type Key = ((i32, i32), [f64; 6], bool);
/// Overlay buffers reused across redraws and the scaled frame they start from.
#[derive(Default)]
pub(super) struct Cache {
    backdrop: Option<(Arc<Frame>, Key, Pixmap)>,
    slots: Vec<Slot>,
}
impl Drop for Cache {
    fn drop(&mut self) {
        clear(&mut self.slots);
    }
}
fn clear(slots: &mut Vec<Slot>) {
    for slot in slots.drain(..) {
        slot.buffer.destroy();
    }
}
/// A buffer of `size` the compositor released, reusing those of the same size.
fn slot<'a>(
    slots: &'a mut Vec<Slot>,
    size: (i32, i32),
    (shm, abgr): (&wl_shm::WlShm, bool),
    qh: &QueueHandle<App>,
) -> Result<&'a mut Slot> {
    if (slots.first()).is_some_and(|s| (s.pixels.width, s.pixels.height) != size) {
        clear(slots);
    }
    let index = match slots.iter().position(|s| !s.busy.load(Ordering::Relaxed)) {
        Some(index) => index,
        None => {
            let pixels = Pixels::new(size.0, size.1)?;
            let busy = Busy::default();
            let buffer = wayland::buffer(shm, &pixels.file, size, abgr, qh, busy.clone());
            slots.push(Slot {
                pixels,
                buffer,
                busy,
            });
            slots.len() - 1
        }
    };
    Ok(&mut slots[index])
}

/// A tile of the dark checkerboard shown behind transparent pixels in edit mode.
fn checker(scale: i32) -> Option<Pixmap> {
    let cell = 8 * scale.max(1) as u32;
    let mut tile = Pixmap::new(2 * cell, 2 * cell)?;
    tile.fill(Color::from_rgba8(0x26, 0x26, 0x28, 255));
    let light = rgba(0x303033, 1.0);
    for (x, y) in [(cell, 0), (0, cell)] {
        if let Some(rect) = SkRect::from_xywh(x as f32, y as f32, cell as f32, cell as f32) {
            tile.fill_rect(rect, &light, Transform::identity(), None);
        }
    }
    Some(tile)
}

/// Draws `base` where `placement` maps its pixels, over a checkerboard and the editor background
/// in edit mode.
fn backdrop(base: &Frame, ((bw, bh), placement, editing): Key, scale: i32) -> Result<Pixmap> {
    let mut canvas = Pixmap::new(bw as u32, bh as u32).ok_or("invalid HUD size")?;
    if editing {
        canvas.fill(Color::from_rgba8(22, 22, 22, 255));
    }
    let tile = if editing { checker(scale) } else { None };
    let map = base.map()?;
    let source = PixmapRef::from_bytes(&map, base.width as u32, base.height as u32)
        .ok_or("invalid frame size")?;
    // Whole pixel moves, quarter turns and mirrors copy pixels exactly.
    let snapped = placement.map(f64::round);
    let exact = placement
        .iter()
        .zip(&snapped)
        .all(|(v, s)| (v - s).abs() < 1e-6)
        && snapped[..4].iter().all(|v| v.abs() <= 1.0);
    let paint = PixmapPaint {
        blend_mode: if editing {
            BlendMode::SourceOver
        } else {
            BlendMode::Source
        },
        quality: if exact {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bilinear
        },
        ..Default::default()
    };
    let [a, b, c, d, e, f] = if exact { snapped } else { placement }.map(|v| v as f32);
    let transform = Transform::from_row(a, b, c, d, e, f);
    let area = SkRect::from_xywh(0.0, 0.0, base.width as f32, base.height as f32);
    let footprint = area.map(PathBuilder::from_rect);
    // Dragging the rotation redraws this every frame, so bands of rows draw on separate cores.
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let (stride, rows) = (bw as usize * 4, (bh as usize).div_ceil(threads));
    std::thread::scope(|scope| {
        for (index, band) in canvas.data_mut().chunks_mut(rows * stride).enumerate() {
            let (tile, footprint) = (tile.as_ref(), footprint.as_ref());
            scope.spawn(move || {
                let height = (band.len() / stride) as u32;
                if let Some(mut band) = PixmapMut::from_bytes(band, bw as u32, height) {
                    let top = (index * rows) as f32;
                    let transform = transform.post_translate(0.0, -top);
                    // The checkerboard stays aligned to the window under the image.
                    if let (Some(tile), Some(path)) =
                        (tile, footprint.and_then(|p| p.clone().transform(transform)))
                    {
                        let paint = Paint {
                            shader: Pattern::new(
                                tile.as_ref(),
                                SpreadMode::Repeat,
                                FilterQuality::Nearest,
                                1.0,
                                Transform::from_translate(0.0, -top),
                            ),
                            anti_alias: false,
                            ..Default::default()
                        };
                        band.fill_path(
                            &path,
                            &paint,
                            FillRule::Winding,
                            Transform::identity(),
                            None,
                        );
                    }
                    band.draw_pixmap(0, 0, source, &paint, transform, None);
                }
            });
        }
    });
    Ok(canvas)
}

/// Draws `base` where `placement` maps its pixels with the crop box or stretch handles over
/// it in edit mode and a toast on top, into a buffer the compositor released.
pub(super) fn compose(
    pin: &Pin,
    cache: &mut Cache,
    base: &Arc<Frame>,
    placement: [f64; 6],
    labels: &mut Labels,
    shm: (&wl_shm::WlShm, bool),
    qh: &QueueHandle<App>,
) -> Result<wl_buffer::WlBuffer> {
    let scale = pin.scale as f32;
    let size @ (bw, bh) = (pin.size.0 * pin.scale, pin.size.1 * pin.scale);
    let editing = pin.editing();
    let key = (size, placement, editing);
    // Pointer motion only moves the crop box and handles, so the drawn image is reused.
    let backdrop = match &mut cache.backdrop {
        Some((frame, k, pixmap)) if Arc::ptr_eq(frame, base) && *k == key => pixmap,
        cached => {
            &mut cached
                .insert((base.clone(), key, backdrop(base, key, pin.scale)?))
                .2
        }
    };
    let slot = slot(&mut cache.slots, size, shm, qh)?;
    slot.pixels.mapping.copy_from_slice(backdrop.data());
    let mut canvas = PixmapMut::from_bytes(&mut slot.pixels.mapping, bw as u32, bh as u32)
        .ok_or("invalid HUD size")?;
    let window = (pin.size.0 as f32, pin.size.1 as f32);
    if let Some(editor) = pin.editor.as_deref().filter(|_| editing) {
        if editor.comparing {
            pill(
                &mut canvas,
                labels,
                "Original",
                (12.0, 12.0),
                (-1.0, -1.0),
                window,
                scale,
            );
        } else if editor.turning.is_none() {
            if let Some(view) = pin.crop_view() {
                draw_crop(&mut canvas, labels, window, &view, scale);
            }
            if let Some(rect) = pin.scale_rect() {
                draw_stretch(&mut canvas, window, rect, scale);
            }
        }
    }
    if let Some((text, _)) = &pin.toast {
        draw_toast(&mut canvas, labels, text, window, scale);
    }
    slot.busy.store(true, Ordering::Relaxed);
    Ok(slot.buffer.clone())
}

/// Identifies the dock surface of a pin.
pub(super) struct DockOf(pub(super) u64);
/// The dock of an editing pin, a desynchronized subsurface below the image that leaves the
/// window geometry, and so the window position, untouched.
pub(super) struct Dock {
    id: u64,
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    compositor: wl_compositor::WlCompositor,
    slots: Vec<Slot>,
    /// The card and shadow drawn for a card width and scale.
    background: Option<((i32, i32), Pixmap)>,
    position: Option<(i32, i32)>,
    pub(super) callback: Option<(wl_callback::WlCallback, Instant)>,
}
impl Dock {
    pub(super) fn new(
        id: u64,
        compositor: &wl_compositor::WlCompositor,
        surface: wl_surface::WlSurface,
        subsurface: wl_subsurface::WlSubsurface,
    ) -> Self {
        // Hover and tooltips redraw only the dock, without committing the image.
        subsurface.set_desync();
        Self {
            id,
            surface,
            subsurface,
            compositor: compositor.clone(),
            slots: Vec::new(),
            background: None,
            position: None,
            callback: None,
        }
    }
    /// Whether a redraw would reach the screen, or the compositor withholds frames.
    pub(super) fn ready(&self, now: Instant) -> bool {
        self.next_frame().is_none_or(|at| at <= now)
    }
    /// When a pending frame callback stops holding back redraws.
    pub(super) fn next_frame(&self) -> Option<Instant> {
        let (_, armed) = self.callback.as_ref()?;
        Some(*armed + std::time::Duration::from_millis(250))
    }
    /// Whether the dock of `pin` must move or change size, which the image commit applies.
    pub(super) fn stale(&self, pin: &Pin) -> bool {
        let (_, _, width) = pin.card();
        self.position != Some(pin.dock_origin())
            || self
                .background
                .as_ref()
                .is_none_or(|(k, _)| *k != (width, pin.scale))
    }
    /// Draws the dock of `pin` and commits it. Its position applies with the next image commit.
    pub(super) fn show(
        &mut self,
        pin: &Pin,
        labels: &mut Labels,
        (shm, abgr): (&wl_shm::WlShm, bool),
        qh: &QueueHandle<App>,
    ) -> Result<()> {
        let editor = pin.editor.as_deref().ok_or("the pin is not editing")?;
        let (_, _, width) = pin.card();
        let key = (width, pin.scale);
        if self.background.as_ref().is_none_or(|(k, _)| *k != key) {
            let pixmap = background(width, pin.scale as f32).ok_or("invalid dock size")?;
            self.background = Some((key, pixmap));
            // Only the card takes input, and it is opaque away from its corners.
            let (input, opaque) = (
                self.compositor.create_region(qh, ()),
                self.compositor.create_region(qh, ()),
            );
            input.add(SIDE, BAND, width, CARD_H);
            opaque.add(SIDE + 12, BAND, width - 24, CARD_H);
            opaque.add(SIDE, BAND + 12, width, CARD_H - 24);
            self.surface.set_input_region(Some(&input));
            self.surface.set_opaque_region(Some(&opaque));
            input.destroy();
            opaque.destroy();
        }
        let background = &self.background.as_ref().unwrap().1;
        let size @ (bw, bh) = (background.width() as i32, background.height() as i32);
        let slot = slot(&mut self.slots, size, (shm, abgr), qh)?;
        let mut canvas = PixmapMut::from_bytes(&mut slot.pixels.mapping, bw as u32, bh as u32)
            .ok_or("invalid dock size")?;
        draw_dock(
            &mut canvas,
            background,
            editor,
            labels,
            width,
            pin.scale as f32,
        );
        if !abgr {
            for pixel in slot.pixels.mapping.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        slot.busy.store(true, Ordering::Relaxed);
        self.surface.set_buffer_scale(pin.scale);
        self.surface.attach(Some(&slot.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, bw, bh);
        self.callback = Some((self.surface.frame(qh, DockOf(self.id)), Instant::now()));
        self.surface.commit();
        let position = pin.dock_origin();
        if self.position != Some(position) {
            self.subsurface.set_position(position.0, position.1);
            self.position = Some(position);
        }
        Ok(())
    }
}
impl Drop for Dock {
    fn drop(&mut self) {
        clear(&mut self.slots);
        self.subsurface.destroy();
        self.surface.destroy();
    }
}
