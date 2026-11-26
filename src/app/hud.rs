//! Draws the editor dock below a pin's image, the crop and stretch handles over it and status
//! messages.
use super::{
    App, Pin,
    editor::{Control, Editor, Lossy, Tool, scale_fraction},
    wayland,
};
use crate::{
    Result, cutout,
    encode::Format,
    shm::{Frame, Pixels},
};
use resvg::{
    tiny_skia::{
        BlendMode, Color, FillRule, FilterQuality, Paint, Path, PathBuilder, Pixmap, PixmapMut,
        PixmapPaint, PixmapRef, Rect as SkRect, Transform,
    },
    usvg::{self, fontdb},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{wl_buffer, wl_shm, wl_subsurface, wl_surface},
};

const FONT: f32 = 12.0;
const ROW: f32 = 26.0;
const PAD: f32 = 6.0;
const GAP: f32 = 4.0;
const INSET: f32 = 8.0;
const MARGIN: f32 = 10.0;
const SLIDER: f32 = 120.0;
const SCRUBBER: f32 = 280.0;
/// How far from the crop frame its edges and corners can be grabbed.
const GRAB: f32 = 18.0;
/// The widest scale label, which keeps the slider still while the size changes.
const SCALE_WIDEST: &str = "00000×00000  000%";
/// Logical height of the dock: two rows of tab controls, a divider and the tab bar.
pub(super) const DOCK: i32 = (4.0 * PAD + 3.0 * ROW + GAP) as i32;
const FORMATS: [(Option<Format>, &str); 11] = [
    (None, "Same"),
    (Some(Format::Png), "PNG"),
    (Some(Format::Jpeg), "JPEG"),
    (Some(Format::WebP), "WebP"),
    (Some(Format::Avif), "AVIF"),
    (Some(Format::Jxl), "JXL"),
    (Some(Format::Tiff), "TIFF"),
    (Some(Format::Bmp), "BMP"),
    (Some(Format::Gif), "GIF"),
    (Some(Format::Ico), "ICO"),
    (Some(Format::Qoi), "QOI"),
];
const TONES: [&str; 3] = ["Brightness", "Contrast", "Saturation"];
const TABS: [(Tool, &str); 4] = [
    (Tool::Adjust, "Adjust"),
    (Tool::Crop, "Crop"),
    (Tool::Cutout, "Cutout"),
    (Tool::Export, "Export"),
];

/// A rectangle `(x, y, width, height)` in logical window pixels.
pub(super) type Rect = (f32, f32, f32, f32);
pub(super) fn contains((x, y, w, h): Rect, (px, py): (f32, f32)) -> bool {
    px >= x && py >= y && px < x + w && py < y + h
}

/// Rendered text, cached by content and pixel size.
#[derive(Default)]
pub(super) struct Labels(HashMap<(String, u32), Option<Pixmap>>);
impl Labels {
    fn get(&mut self, text: &str, scale: f32) -> Option<&Pixmap> {
        let px = FONT * scale;
        let key = (text.to_owned(), px.to_bits());
        if self.0.len() > 512 && !self.0.contains_key(&key) {
            self.0.clear();
        }
        self.0
            .entry(key)
            .or_insert_with(|| render_text(text, px))
            .as_ref()
    }
    fn width(&mut self, text: &str, scale: f32) -> f32 {
        self.get(text, scale)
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

fn render_text(text: &str, px: f32) -> Option<Pixmap> {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let width = px * (text.chars().count() as f32 + 2.0);
    let height = (px * 1.5).ceil();
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='{height}'>\
         <text x='0' y='{}' font-family='DejaVu Sans, sans-serif' font-size='{px}' \
         fill='#fff' xml:space='preserve'>{escaped}</text></svg>",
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

enum Look {
    /// The dock background with the divider above the tab bar.
    Dock,
    Button {
        label: String,
        on: bool,
        enabled: bool,
        /// Marks an adjusted parameter.
        dot: bool,
    },
    Slider(f32),
    /// Tick marks with the value marked and filled from the center.
    Scrubber(f32),
    Progress(f32),
    Text(String),
}
pub(super) struct Widget {
    pub(super) rect: Rect,
    pub(super) control: Option<Control>,
    look: Look,
}
struct Item {
    width: f32,
    control: Option<Control>,
    look: Look,
}
impl Item {
    fn set(mut self, enabled: bool, dot: bool) -> Self {
        if let Look::Button {
            enabled: e, dot: d, ..
        } = &mut self.look
        {
            (*e, *d) = (enabled, dot);
        }
        self
    }
}

fn button(labels: &mut Labels, scale: f32, label: &str, control: Control, on: bool) -> Item {
    Item {
        width: labels.width(label, scale) + 2.0 * INSET,
        control: Some(control),
        look: Look::Button {
            label: label.to_owned(),
            on,
            enabled: true,
            dot: false,
        },
    }
}
fn text(labels: &mut Labels, scale: f32, label: String, width: Option<f32>) -> Item {
    Item {
        width: width.unwrap_or_else(|| labels.width(&label, scale) + INSET),
        control: None,
        look: Look::Text(label),
    }
}
fn bar(control: Option<Control>, width: f32, look: Look) -> Item {
    Item {
        width,
        control,
        look,
    }
}

/// Places `items` in a row from `left` at `y`.
fn place(widgets: &mut Vec<Widget>, items: Vec<Item>, mut left: f32, y: f32) {
    for item in items {
        widgets.push(Widget {
            rect: (left, y, item.width, ROW),
            control: item.control,
            look: item.look,
        });
        left += item.width + GAP;
    }
}
fn row(widgets: &mut Vec<Widget>, items: Vec<Item>, center: f32, y: f32) {
    let width =
        items.iter().map(|i| i.width).sum::<f32>() + GAP * items.len().saturating_sub(1) as f32;
    place(widgets, items, (center - width / 2.0).round(), y);
}

fn signed(value: i8) -> String {
    if value == 0 {
        "0".into()
    } else {
        format!("{value:+}")
    }
}

fn adjust(editor: &Editor, labels: &mut Labels, scale: f32) -> [Vec<Item>; 2] {
    let state = editor.history.current;
    let values = [state.brightness, state.contrast, state.saturation];
    let params = (0..3)
        .map(|i| {
            button(labels, scale, TONES[i], Control::Param(i), editor.tone == i)
                .set(true, values[i] != 0)
        })
        .collect();
    let value = values[editor.tone];
    let width = labels.width("-100", scale) + INSET;
    let fraction = (f32::from(value) + 100.0) / 200.0;
    let scrubber = vec![
        bar(Some(Control::Tone), SCRUBBER, Look::Scrubber(fraction)),
        text(labels, scale, signed(value), Some(width)),
    ];
    [params, scrubber]
}

fn crop(editor: &Editor, labels: &mut Labels, scale: f32) -> [Vec<Item>; 2] {
    let live = editor.live();
    let tools = vec![
        button(
            labels,
            scale,
            "Rotate",
            Control::Scaling(false),
            !editor.scaling,
        )
        .set(true, live.rotate != 0),
        button(
            labels,
            scale,
            "Scale",
            Control::Scaling(true),
            editor.scaling,
        )
        .set(true, live.resize.is_some() || live.flip_h || live.flip_v),
    ];
    let slider = if editor.scaling {
        let percent = editor.percent();
        let (w, h) = live.output(editor.size);
        let width = labels.width(SCALE_WIDEST, scale) + INSET;
        let fraction = scale_fraction(percent);
        vec![
            bar(Some(Control::Scale), SCRUBBER, Look::Scrubber(fraction)),
            text(
                labels,
                scale,
                format!("{w}×{h}  {percent:.0}%"),
                Some(width),
            ),
        ]
    } else {
        let angle = live.rotate;
        let width = labels.width("-180.0°", scale) + INSET;
        let fraction = (f32::from(angle) + 1800.0) / 3600.0;
        let degrees = match angle {
            0 => "0°".into(),
            _ if angle % 10 == 0 => format!("{:+}°", angle / 10),
            _ => format!("{:+.1}°", f32::from(angle) / 10.0),
        };
        vec![
            bar(Some(Control::Rotate), SCRUBBER, Look::Scrubber(fraction)),
            text(labels, scale, degrees, Some(width)),
        ]
    };
    [tools, slider]
}

fn cutout(editor: &Editor, labels: &mut Labels, scale: f32) -> [Vec<Item>; 2] {
    if editor.confirm {
        let size = cutout::BYTES / 1_000_000;
        let prompt = format!("Download RMBG-1.4 ({size} MB) for offline cutout?");
        return [
            vec![text(labels, scale, prompt, None)],
            vec![
                button(labels, scale, "Download", Control::Download, true),
                button(labels, scale, "Cancel", Control::Cancel, false),
            ],
        ];
    }
    if let Some((status, progress)) = editor.cut_status() {
        let bar = progress.map(|p| bar(None, SCRUBBER, Look::Progress(p)));
        return [
            vec![text(labels, scale, status, None)],
            bar.into_iter().collect(),
        ];
    }
    let state = editor.history.current;
    let removed = state.cutout.is_some();
    let (status, action) = match (removed, state.crop) {
        (true, _) => ("Background removed", "Restore background"),
        (false, Some(_)) => ("Only the cropped area is used", "Remove background"),
        (false, None) => ("Crop first to pick one subject", "Remove background"),
    };
    [
        vec![text(labels, scale, status.into(), None)],
        vec![button(labels, scale, action, Control::Cutout, removed)],
    ]
}

fn export(editor: &Editor, labels: &mut Labels, scale: f32) -> [Vec<Item>; 2] {
    let settings = editor.export;
    let formats = FORMATS
        .iter()
        .map(|&(format, label)| {
            let on = settings.format == format;
            button(labels, scale, label, Control::Format(format), on)
        })
        .collect();
    let mut options = Vec::new();
    let lossy = editor.lossy();
    if lossy == Lossy::Choice {
        options.push(button(
            labels,
            scale,
            "Lossless",
            Control::Lossy(false),
            !settings.lossy,
        ));
        options.push(button(
            labels,
            scale,
            "Lossy",
            Control::Lossy(true),
            settings.lossy,
        ));
    }
    if lossy == Lossy::Always || (lossy == Lossy::Choice && settings.lossy) {
        let fraction = f32::from(settings.quality - 1) / 99.0;
        options.push(bar(Some(Control::Quality), SLIDER, Look::Slider(fraction)));
        let width = labels.width("100", scale) + INSET;
        let quality = settings.quality.to_string();
        options.push(text(labels, scale, quality, Some(width)));
    }
    options.push(button(
        labels,
        scale,
        "Metadata",
        Control::Keep,
        settings.keep,
    ));
    options.push(text(labels, scale, editor.estimate_text(), None));
    options.push(button(labels, scale, "Save", Control::Save, false));
    if let Some(enabled) = editor.can_overwrite() {
        let overwrite = button(labels, scale, "Overwrite", Control::Overwrite, false);
        options.push(overwrite.set(enabled, false));
    }
    [formats, options]
}

/// Lays out the dock of `editor` at a logical `width`, showing `toast` in place of the tab
/// controls.
pub(super) fn layout(
    editor: &Editor,
    toast: Option<&str>,
    labels: &mut Labels,
    scale: f32,
    width: f32,
) -> Vec<Widget> {
    let mut widgets = vec![Widget {
        rect: (0.0, 0.0, width, DOCK as f32),
        control: None,
        look: Look::Dock,
    }];
    let center = width / 2.0;
    if let Some(toast) = toast {
        widgets.push(Widget {
            rect: (0.0, PAD, width, 2.0 * ROW + GAP),
            control: None,
            look: Look::Text(toast.into()),
        });
    } else {
        let rows = match editor.tool {
            Tool::Adjust => adjust(editor, labels, scale),
            Tool::Crop => crop(editor, labels, scale),
            Tool::Cutout => cutout(editor, labels, scale),
            Tool::Export => export(editor, labels, scale),
        };
        for (index, items) in rows.into_iter().enumerate() {
            row(
                &mut widgets,
                items,
                center,
                PAD + index as f32 * (ROW + GAP),
            );
        }
    }
    let y = 3.0 * PAD + 2.0 * ROW + GAP;
    let edited = !editor.live().is_identity() || editor.confirm || editor.cutting.is_some();
    let reset = button(labels, scale, "Reset", Control::Reset, false).set(edited, false);
    place(&mut widgets, vec![reset], MARGIN, y);
    let done = button(labels, scale, "Done", Control::Done, false);
    let left = width - MARGIN - done.width;
    place(&mut widgets, vec![done], left, y);
    let tabs = TABS
        .map(|(tab, label)| button(labels, scale, label, Control::Tab(tab), editor.tool == tab));
    row(&mut widgets, tabs.into(), center, y);
    widgets
}

fn pills(labels: &mut Labels, scale: f32, list: &[&str]) -> f32 {
    list.iter()
        .map(|label| labels.width(label, scale) + 2.0 * INSET + GAP)
        .sum()
}

/// The smallest logical window width that fits every row of the dock.
pub(super) fn min_width(labels: &mut Labels, scale: f32) -> i32 {
    let formats = pills(labels, scale, &FORMATS.map(|(_, label)| label));
    let options = pills(
        labels,
        scale,
        &["Lossless", "Lossy", "Metadata", "Save", "Overwrite"],
    ) + SLIDER
        + labels.width("100", scale)
        + labels.width("000.0 KiB → 000.0 KiB", scale)
        + 2.0 * (INSET + GAP);
    let size = SCRUBBER + labels.width(SCALE_WIDEST, scale) + INSET + GAP;
    let side = pills(labels, scale, &["Reset"]).max(pills(labels, scale, &["Done"]));
    let tabs = pills(labels, scale, &TABS.map(|(_, label)| label)) + 2.0 * side;
    (formats.max(options).max(size).max(tabs) + 2.0 * MARGIN).ceil() as i32
}

pub(super) enum Hit {
    None,
    Panel,
    Control(Control, Rect),
}
pub(super) fn hit(widgets: &[Widget], point: (f32, f32)) -> Hit {
    let mut hit = Hit::None;
    for widget in widgets.iter().filter(|w| contains(w.rect, point)) {
        let enabled = !matches!(widget.look, Look::Button { enabled: false, .. });
        hit = match widget.control {
            Some(control) if enabled => Hit::Control(control, widget.rect),
            _ => Hit::Panel,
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

fn color(gray: u8, alpha: u8) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(gray, gray, gray, alpha));
    paint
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
fn circle(canvas: &mut PixmapMut, (x, y): (f32, f32), radius: f32, paint: &Paint, scale: f32) {
    if let Some(path) = PathBuilder::from_circle(x * scale, y * scale, radius * scale) {
        canvas.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}
/// Draws `text` centered in `rect`.
fn label(
    canvas: &mut PixmapMut,
    labels: &mut Labels,
    text: &str,
    rect: Rect,
    scale: f32,
    opacity: f32,
) {
    let Some(pixmap) = labels.get(text, scale) else {
        return;
    };
    let (x, y, w, h) = rect;
    let left = x * scale + (w * scale - pixmap.width() as f32) / 2.0;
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

fn draw_widgets(
    canvas: &mut PixmapMut,
    widgets: &[Widget],
    hover: Option<Control>,
    labels: &mut Labels,
    scale: f32,
) {
    for widget in widgets {
        let rect @ (x, y, w, h) = widget.rect;
        let hovered = hover.is_some() && hover == widget.control;
        let (left, right, middle) = (x + 6.0, x + w - 6.0, y + h / 2.0);
        match &widget.look {
            Look::Dock => {
                square(canvas, rect, &color(28, 255), scale);
                let divider = (x, y + 2.0 * PAD + 2.0 * ROW + GAP, w, 1.0);
                square(canvas, divider, &color(255, 20), scale);
            }
            Look::Button {
                label: text,
                on,
                enabled,
                dot,
            } => {
                let background = match (on, hovered && *enabled) {
                    (true, _) => Some(64),
                    (false, true) => Some(34),
                    _ => None,
                };
                if let Some(alpha) = background {
                    fill(canvas, rect, 5.0, &color(255, alpha), scale);
                }
                let opacity = if *enabled { 1.0 } else { 0.35 };
                label(canvas, labels, text, rect, scale, opacity);
                if *dot {
                    circle(
                        canvas,
                        (x + w / 2.0, y + h - 3.0),
                        1.5,
                        &color(255, 230),
                        scale,
                    );
                }
            }
            Look::Text(text) => label(canvas, labels, text, rect, scale, 0.75),
            Look::Slider(fraction) => {
                let knob = left + (right - left) * fraction.clamp(0.0, 1.0);
                let track = (left, middle - 1.5, right - left, 3.0);
                fill(canvas, track, 1.5, &color(255, 60), scale);
                let done = (left, middle - 1.5, knob - left, 3.0);
                fill(canvas, done, 1.5, &color(255, 200), scale);
                let radius = if hovered { 6.0 } else { 5.0 };
                circle(canvas, (knob, middle), radius, &color(255, 255), scale);
            }
            Look::Scrubber(fraction) => {
                let fraction = fraction.clamp(0.0, 1.0);
                let (low, high) = (fraction.min(0.5), fraction.max(0.5));
                for tick in 0..=40 {
                    let f = tick as f32 / 40.0;
                    let length = match tick {
                        20 => 14.0,
                        _ if tick % 10 == 0 => 10.0,
                        _ => 6.0,
                    };
                    let alpha = if low < high && (low..=high).contains(&f) {
                        200
                    } else {
                        70
                    };
                    let line = (
                        left + (right - left) * f - 0.5,
                        middle - length / 2.0,
                        1.0,
                        length,
                    );
                    square(canvas, line, &color(255, alpha), scale);
                }
                let knob = left + (right - left) * fraction;
                let width = if hovered { 3.0 } else { 2.0 };
                let line = (knob - width / 2.0, y + 3.0, width, h - 6.0);
                fill(canvas, line, 1.0, &color(255, 255), scale);
            }
            Look::Progress(fraction) => {
                let track = (x, middle - 2.0, w, 4.0);
                fill(canvas, track, 2.0, &color(255, 50), scale);
                let done = (x, middle - 2.0, w * fraction.clamp(0.0, 1.0), 4.0);
                fill(canvas, done, 2.0, &color(255, 220), scale);
            }
        }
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

/// Dims the window outside the crop box and outlines the box with a rule-of-thirds grid,
/// corner brackets and edge bars.
fn draw_crop(canvas: &mut PixmapMut, window: (f32, f32), crop: Rect, scale: f32) {
    let (cx, cy, cw, ch) = (0.0, 0.0, window.0, window.1);
    let (x, y, w, h) = crop;
    let dim = color(0, 140);
    let bands = [
        (cx, cy, cw, y - cy),
        (cx, y + h, cw, cy + ch - y - h),
        (cx, y, x - cx, h),
        (x + w, y, cx + cw - x - w, h),
    ];
    for band in bands {
        square(canvas, band, &dim, scale);
    }
    let grid = [1.0, 2.0].map(|third| {
        [
            (x + w * third / 3.0, y, 1.0, h),
            (x, y + h * third / 3.0, w, 1.0),
        ]
    });
    let grid = grid.as_flattened();
    let border = outline(crop);
    let (thick, arm) = (3.0, (w / 2.0).min(h / 2.0).min(18.0));
    let between = |x0: f32, x1: f32, y0: f32, y1: f32| {
        (x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
    };
    let mut handles = Vec::with_capacity(12);
    for (fx, fy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        // Brackets stay inside the frame, which can touch the window edges.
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
        handles.push((left, y, across, thick));
        handles.push((left, y + h - thick, across, thick));
    }
    if upright >= 6.0 {
        let top = y + (h - upright) / 2.0;
        handles.push((x, top, thick, upright));
        handles.push((x + w - thick, top, thick, upright));
    }
    // Dark halos keep the white lines readable on bright photos.
    halo(canvas, grid, &color(0, 90), scale);
    halo(canvas, border.iter().chain(&handles), &color(0, 180), scale);
    for (rects, alpha) in [(grid, 80), (&border[..], 230), (&handles[..], 255)] {
        for &rect in rects {
            square(canvas, rect, &color(255, alpha), scale);
        }
    }
}

/// Outlines the stretched image with square handles on its edges and corners, kept inside
/// the window.
fn draw_stretch(canvas: &mut PixmapMut, window: (f32, f32), rect: Rect, scale: f32) {
    const SIDE: f32 = 8.0;
    let (x, y, w, h) = rect;
    let mut handles = Vec::with_capacity(8);
    for fy in [0.0, 0.5, 1.0] {
        for fx in [0.0, 0.5, 1.0] {
            if (fx, fy) != (0.5, 0.5) {
                let left = (x + w * fx - SIDE / 2.0).min(window.0 - SIDE).max(0.0);
                let top = (y + h * fy - SIDE / 2.0).min(window.1 - SIDE).max(0.0);
                handles.push((left, top, SIDE, SIDE));
            }
        }
    }
    let border = outline(rect);
    halo(canvas, border.iter().chain(&handles), &color(0, 180), scale);
    for (rects, alpha) in [(&border[..], 230), (&handles[..], 255)] {
        for &rect in rects {
            square(canvas, rect, &color(255, alpha), scale);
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

fn draw_toast(canvas: &mut PixmapMut, labels: &mut Labels, text: &str, width: f32, scale: f32) {
    let w = labels.width(text, scale) + 2.0 * (INSET + PAD);
    let rect = ((width - w) / 2.0, MARGIN, w, ROW + PAD);
    fill(canvas, rect, 8.0, &color(20, 214), scale);
    label(canvas, labels, text, rect, scale, 1.0);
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

/// Draws `base` where `placement` maps its pixels, over the editor background in edit mode.
fn backdrop(base: &Frame, ((bw, bh), placement, editing): Key) -> Result<Pixmap> {
    let mut canvas = Pixmap::new(bw as u32, bh as u32).ok_or("invalid HUD size")?;
    if editing {
        canvas.fill(Color::from_rgba8(22, 22, 22, 255));
    }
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
        blend_mode: BlendMode::Source,
        quality: if exact {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bilinear
        },
        ..Default::default()
    };
    let [a, b, c, d, e, f] = if exact { snapped } else { placement }.map(|v| v as f32);
    let transform = Transform::from_row(a, b, c, d, e, f);
    // Dragging the rotation redraws this every frame, so bands of rows draw on separate cores.
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let (stride, rows) = (bw as usize * 4, (bh as usize).div_ceil(threads));
    std::thread::scope(|scope| {
        for (index, band) in canvas.data_mut().chunks_mut(rows * stride).enumerate() {
            scope.spawn(move || {
                let height = (band.len() / stride) as u32;
                if let Some(mut band) = PixmapMut::from_bytes(band, bw as u32, height) {
                    let top = (index * rows) as f32;
                    let transform = transform.post_translate(0.0, -top);
                    band.draw_pixmap(0, 0, source, &paint, transform, None);
                }
            });
        }
    });
    Ok(canvas)
}

/// Draws `base` where `placement` maps its pixels with the crop box or stretch handles over
/// it in edit mode, or a toast on top otherwise, into a buffer the compositor released.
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
        cached => &mut cached.insert((base.clone(), key, backdrop(base, key)?)).2,
    };
    let slot = slot(&mut cache.slots, size, shm, qh)?;
    slot.pixels.mapping.copy_from_slice(backdrop.data());
    let mut canvas = PixmapMut::from_bytes(&mut slot.pixels.mapping, bw as u32, bh as u32)
        .ok_or("invalid HUD size")?;
    let window = (pin.size.0 as f32, pin.size.1 as f32);
    if editing {
        if let Some(crop) = pin.crop_rect() {
            draw_crop(&mut canvas, window, crop, scale);
        }
        if let Some(rect) = pin.scale_rect() {
            draw_stretch(&mut canvas, window, rect, scale);
        }
    } else if let Some((text, _)) = &pin.toast {
        draw_toast(&mut canvas, labels, text, window.0, scale);
    }
    slot.busy.store(true, Ordering::Relaxed);
    Ok(slot.buffer.clone())
}

/// Identifies the dock surface of a pin.
pub(super) struct DockOf(pub(super) u64);
/// The dock of an editing pin, a subsurface below the image that leaves the window geometry,
/// and so the window position, untouched.
pub(super) struct Dock {
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    cache: Cache,
}
impl Dock {
    pub(super) fn new(
        surface: wl_surface::WlSurface,
        subsurface: wl_subsurface::WlSubsurface,
    ) -> Self {
        Self {
            surface,
            subsurface,
            cache: Cache::default(),
        }
    }
    /// Draws the dock of `pin` and commits it, which shows once the image surface commits.
    pub(super) fn show(
        &mut self,
        pin: &Pin,
        labels: &mut Labels,
        shm: (&wl_shm::WlShm, bool),
        qh: &QueueHandle<App>,
    ) -> Result<()> {
        let editor = pin.editor.as_deref().ok_or("the pin is not editing")?;
        let (x, y, width) = pin.dock_rect();
        let size @ (bw, bh) = (width * pin.scale, DOCK * pin.scale);
        let slot = slot(&mut self.cache.slots, size, shm, qh)?;
        let mut canvas = PixmapMut::from_bytes(&mut slot.pixels.mapping, bw as u32, bh as u32)
            .ok_or("invalid HUD size")?;
        let scale = pin.scale as f32;
        let toast = pin.toast.as_ref().map(|(text, _)| text.as_str());
        let widgets = layout(editor, toast, labels, scale, width as f32);
        draw_widgets(&mut canvas, &widgets, editor.hover, labels, scale);
        slot.busy.store(true, Ordering::Relaxed);
        self.surface.set_buffer_scale(pin.scale);
        self.surface.attach(Some(&slot.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, bw, bh);
        self.surface.commit();
        self.subsurface.set_position(x, y);
        Ok(())
    }
}
impl Drop for Dock {
    fn drop(&mut self) {
        self.subsurface.destroy();
        self.surface.destroy();
    }
}
