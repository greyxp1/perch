//! Edit mode of a pin: tools, background previews, size estimates, saving and copying.
use super::{App, Pin, Work, hud, inspect::ease, worker::Worker};
use crate::{
    cutout,
    document::{Source, fit_in, scaled},
    edit::{EditState, History, Rect},
    encode::{
        self, CompressOptions, ConvertOptions, Format, Raster,
        cli::{size, write},
    },
    shm::{Frame, Pixels},
};
use std::{
    borrow::Cow,
    f64::consts::FRAC_PI_2,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use wayland_client::QueueHandle;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use xkbcommon::xkb::keysyms;

/// A tab of the editor dock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Adjust,
    Crop,
    Resize,
    Cutout,
    Export,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Slider {
    Tone,
    /// The rotation beyond the quarter turns, in degrees.
    Straighten,
    /// The output size in percent of the cropped size.
    Scale,
    Quality,
}
impl Slider {
    fn range(self) -> (f64, f64) {
        match self {
            Slider::Tone => (-100.0, 100.0),
            // Staying below 45° keeps the quarter turn, and so the frame, from flipping.
            Slider::Straighten => (-45.0, 44.9),
            Slider::Scale => (10.0, 200.0),
            Slider::Quality => (1.0, 100.0),
        }
    }
    /// The value a double click restores and the detent holds.
    pub(super) fn origin(self) -> f64 {
        match self {
            Slider::Tone | Slider::Straighten => 0.0,
            Slider::Scale => 100.0,
            Slider::Quality => 85.0,
        }
    }
    fn step(self) -> f64 {
        if self == Slider::Straighten { 0.1 } else { 1.0 }
    }
    pub(super) fn fraction(self, value: f64) -> f32 {
        let (low, high) = self.range();
        ((value - low) / (high - low)).clamp(0.0, 1.0) as f32
    }
    fn quantize(self, value: f64) -> f64 {
        let (low, high) = self.range();
        ((value / self.step()).round() * self.step()).clamp(low, high)
    }
}
/// A crop box aspect ratio.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Aspect {
    Free,
    Original,
    Ratio(u8, u8),
}
pub(super) const ASPECTS: [(Aspect, &str); 5] = [
    (Aspect::Free, "Free"),
    (Aspect::Original, "Original"),
    (Aspect::Ratio(1, 1), "1:1"),
    (Aspect::Ratio(4, 3), "4:3"),
    (Aspect::Ratio(16, 9), "16:9"),
];
pub(super) const PRESETS: [u16; 5] = [25, 50, 75, 100, 200];
pub(super) const FORMATS: [(Option<Format>, &str); 11] = [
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
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Tab(Tool),
    /// A quarter turn, clockwise when set.
    Turn(bool),
    FlipH,
    FlipV,
    Aspect(Aspect),
    Slider(Slider),
    /// Selects the tone adjustment the slider changes.
    Param(usize),
    Preset(u16),
    /// Locks the aspect ratio of edge stretches.
    Lock,
    Cutout,
    Download,
    Cancel,
    /// Opens the format picker.
    Menu,
    Format(Option<Format>),
    Lossy(bool),
    Keep,
    Save,
    Overwrite,
    Revert,
    Compare,
    Done,
}
/// Whether the export format offers lossy encoding.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lossy {
    Never,
    Choice,
    Always,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Export {
    /// `None` keeps the source format.
    pub(super) format: Option<Format>,
    pub(super) lossy: bool,
    pub(super) quality: u8,
    pub(super) keep: bool,
}
impl Default for Export {
    fn default() -> Self {
        Self {
            format: None,
            lossy: false,
            quality: 85,
            keep: false,
        }
    }
}
type Key = (EditState, Export);
/// The format an export writes, which keeps a removed background when the source cannot.
fn format((edit, export): Key, source: Option<Format>) -> Format {
    match export.format.or(source).unwrap_or(Format::Png) {
        Format::Jpeg | Format::Bmp if edit.cutout.is_some() && export.format.is_none() => {
            Format::Png
        }
        format => format,
    }
}
/// Progress of a background removal while it runs the model rather than downloading it.
const REMOVING: u32 = u32::MAX;
pub(super) struct Estimate {
    before: usize,
    /// `None` when compressing would not shrink the source.
    after: Option<Arc<Vec<u8>>>,
}

/// An eased transition, which waits for the preview it shows before starting.
#[derive(Clone, Copy)]
pub(super) struct Anim {
    start: Option<Instant>,
    duration: Duration,
}
impl Anim {
    fn now(ms: u64) -> Self {
        Self {
            start: Some(Instant::now()),
            duration: Duration::from_millis(ms),
        }
    }
    fn waiting(ms: u64) -> Self {
        Self {
            start: None,
            ..Self::now(ms)
        }
    }
    fn progress(&self) -> f64 {
        self.start.map_or(0.0, |start| {
            (start.elapsed().as_secs_f64() / self.duration.as_secs_f64()).min(1.0)
        })
    }
    pub(super) fn eased(&self) -> f64 {
        ease(self.progress())
    }
    fn done(&self) -> bool {
        self.start.is_some() && self.progress() >= 1.0
    }
}
/// A quarter turn easing in from the previous orientation and size.
#[derive(Clone, Copy)]
pub(super) struct Turning {
    anim: Anim,
    angle: f64,
    scale: f64,
}

#[derive(Clone, Copy)]
enum Drag {
    /// A slider dragged relative to the press, with the pointer and value it started from and
    /// the edits and quality to restore when cancelled.
    Slider {
        slider: Slider,
        rect: hud::Rect,
        origin: f32,
        from: f64,
        fine: bool,
        moved: bool,
        /// Whether history still needs the pre-drag state.
        pending: bool,
        quality: u8,
    },
    /// The grabbed edges, or `None` for a new box, with the image point and box at the press
    /// and the smallest box size.
    Crop {
        handle: Option<(i8, i8)>,
        from: (f64, f64),
        start: [f64; 4],
        min: (f64, f64),
    },
    /// A stretch from the grabbed edges with the pointer, edits and window rectangle
    /// `[left, top, right, bottom]` of the image at the press, and the rectangle shown now.
    Scale {
        handle: (i8, i8),
        from: (f64, f64),
        start: EditState,
        rect: [f64; 4],
        /// Window pixels per output pixel along each axis.
        per: (f64, f64),
        /// Whether history still needs the pre-drag state.
        pending: bool,
        shown: [f64; 4],
    },
}
/// The smallest crop box side in logical pixels.
const MIN_CROP: f64 = 16.0;
/// The margin around the crop frame, which keeps its corners reachable.
const INSET: f64 = 20.0;
/// Pointer travel that the slider detent holds for.
const DETENT: f64 = 6.0;

/// How the crop view shows the frame that crop boxes refer to, with the rotated image
/// around it.
#[derive(Clone, Copy)]
pub(super) struct Stage {
    /// Window pixels per frame pixel along each axis.
    scale: (f64, f64),
    /// The window position of the frame origin.
    offset: (f64, f64),
    frame: (f64, f64),
}
impl Stage {
    fn rect(&self, [x0, y0, x1, y1]: [f64; 4]) -> hud::Rect {
        let (l, t) = (
            self.offset.0 + x0 * self.scale.0,
            self.offset.1 + y0 * self.scale.1,
        );
        let (r, b) = (
            self.offset.0 + x1 * self.scale.0,
            self.offset.1 + y1 * self.scale.1,
        );
        (l as f32, t as f32, (r - l) as f32, (b - t) as f32)
    }
    fn whole(&self) -> hud::Rect {
        self.rect([0.0, 0.0, self.frame.0, self.frame.1])
    }
    /// The frame point under window point `(x, y)`, clamped to the frame.
    fn point(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            ((x - self.offset.0) / self.scale.0).clamp(0.0, self.frame.0),
            ((y - self.offset.1) / self.scale.1).clamp(0.0, self.frame.1),
        )
    }
    /// The smallest crop box in frame pixels.
    fn min(&self) -> (f64, f64) {
        (
            (MIN_CROP / self.scale.0).clamp(1.0, self.frame.0),
            (MIN_CROP / self.scale.1).clamp(1.0, self.frame.1),
        )
    }
}

/// The mirrors that turn the result of `from` into that of `to`, ignoring resizes and tone.
fn mirror(from: EditState, to: EditState, size: (u32, u32)) -> Option<(bool, bool)> {
    let plain = |s: EditState| EditState {
        resize: None,
        ..s.geometry()
    };
    let (from, to) = (plain(from), plain(to));
    [(false, false), (true, false), (false, true), (true, true)]
        .into_iter()
        .find(|&(h, v)| {
            let mut state = from;
            if h {
                state.flip(size, true);
            }
            if v {
                state.flip(size, false);
            }
            state == to
        })
}

/// The encoded source and its full-resolution pixels, loaded once by the first task needing them.
pub(super) struct Doc {
    source: Arc<Source>,
    cell: OnceLock<Result<Original, String>>,
    /// Alpha of each source area whose background was removed, row by row.
    masks: Mutex<Vec<(Rect, Arc<Vec<u8>>)>>,
}
pub(super) struct Original {
    bytes: Vec<u8>,
    raster: Raster,
    format: Option<Format>,
}
impl Doc {
    fn get(&self) -> Result<&Original, String> {
        let load = || -> crate::Result<Original> {
            let bytes = self.source.read()?;
            let raster = Raster::load(&bytes, self.source.path())?;
            if (raster.width, raster.height) != self.source.size {
                return Err("the image changed while open".into());
            }
            Ok(Original {
                format: Format::detect(&bytes),
                bytes,
                raster,
            })
        };
        let result = self.cell.get_or_init(|| load().map_err(|e| e.to_string()));
        result.as_ref().map_err(Clone::clone)
    }
    fn loaded(&self) -> Option<&Original> {
        self.cell.get()?.as_ref().ok()
    }
    fn mask(&self, region: Rect) -> Option<Arc<Vec<u8>>> {
        let masks = self.masks.lock().unwrap();
        masks
            .iter()
            .find(|(r, _)| *r == region)
            .map(|(_, m)| m.clone())
    }
    /// The pixels `edit` starts from.
    fn raster(&self, edit: &EditState) -> crate::Result<Cow<'_, Raster>> {
        let original = &self.get()?.raster;
        let Some(region @ (x, y, w, h)) = edit.cutout else {
            return Ok(Cow::Borrowed(original));
        };
        let mask = self.mask(region).ok_or("the background is not removed")?;
        let mut raster = original.clone();
        let (x, w) = (x as usize, w as usize);
        let width = raster.width as usize;
        for (row, pixels) in raster.rgba.chunks_exact_mut(width * 4).enumerate() {
            let inside = (y as usize..(y + h) as usize).contains(&row);
            for (column, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                p[3] = if inside && (x..x + w).contains(&column) {
                    mask[(row - y as usize) * w + column - x]
                } else {
                    0
                };
            }
        }
        Ok(Cow::Owned(raster))
    }
}

/// The source pixels of `region` with their background removed, as alpha row by row.
fn cut(doc: &Doc, region: Rect, model: &Path) -> crate::Result<Vec<u8>> {
    let crop = EditState {
        crop: Some(region),
        ..EditState::default()
    };
    let mut raster = crop.render(&doc.get()?.raster, None)?;
    cutout::Model::load(model)?.cut(&mut raster)?;
    Ok(raster
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| p[3])
        .collect())
}

/// What repeated wheel and arrow steps change, which they undo together.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Slider(Slider),
    Nudge,
}

type Cached = (EditState, (u32, u32), Raster);
pub(super) struct Editor {
    serial: u64,
    doc: Arc<Doc>,
    /// Size of the unedited image, which edit coordinates refer to.
    pub(super) size: (u32, u32),
    pub(super) history: History,
    pub(super) active: bool,
    pub(super) tool: Tool,
    /// The tab the crop key returns to.
    back: Tool,
    /// The tone adjustment the slider changes.
    pub(super) tone: usize,
    pub(super) aspect: Aspect,
    /// Whether edge stretches keep the aspect ratio.
    pub(super) lock: bool,
    /// The slider last pressed and when, to reset it on a double click.
    clicked: Option<(Slider, Instant)>,
    /// Corners of the crop box in pixels of the rotated image while cropping.
    crop: [f64; 4],
    drag: Option<Drag>,
    pub(super) hover: Option<Control>,
    hover_since: Instant,
    /// Whether the tooltip of the hovered control shows.
    pub(super) tip: bool,
    /// The button held down, which activates on release over it.
    pub(super) pressed: Option<Control>,
    crop_hover: Option<(i8, i8)>,
    /// Whether the unedited image shows while compare is held.
    pub(super) comparing: bool,
    /// Whether the format picker is open.
    pub(super) menu: bool,
    /// When a first overwrite click stops waiting for the second.
    pub(super) armed: Option<Instant>,
    /// The edits last saved.
    saved: Option<EditState>,
    stepping: Option<(Step, Instant)>,
    /// The image rectangle a tab switch starts from.
    refit: Option<(Anim, hud::Rect)>,
    pub(super) turning: Option<Turning>,
    /// The stretched rectangle a released stretch settles from.
    settle: Option<(Anim, hud::Rect)>,
    /// The tab the tab indicator slides from.
    pub(super) slide: Option<(Anim, Tool)>,
    pub(super) export: Export,
    estimate: Option<(Key, Result<Estimate, String>)>,
    estimating: bool,
    previewing: bool,
    /// The edits and size of the latest preview requested.
    requested: Option<(EditState, (u32, u32))>,
    /// The edits the base frame shows.
    based: Option<EditState>,
    /// The last geometry preview, reused while only tone changes.
    cache: Arc<Mutex<Option<Cached>>>,
    /// Zoom, size, inspection and center to restore when leaving without edits.
    restore: (f64, (i32, i32), bool, (f64, f64)),
    /// Whether the model download waits for confirmation.
    pub(super) confirm: bool,
    /// Download percent or `REMOVING` while the background is being removed.
    pub(super) cutting: Option<Arc<AtomicU32>>,
    /// The progress last drawn.
    seen: u32,
}
/// The resize of `state` to `percent` of its cropped size.
fn percent_size(state: &EditState, size: (u32, u32), percent: f64) -> Option<(u32, u32)> {
    let (w, h) = state.cropped(size);
    let side = |n: u32| ((f64::from(n) * percent / 100.0).round() as u32).max(1);
    let resize = (side(w), side(h));
    (resize != (w, h)).then_some(resize)
}
pub(super) fn tone(state: &mut EditState, index: usize) -> &mut i8 {
    match index {
        0 => &mut state.brightness,
        1 => &mut state.contrast,
        _ => &mut state.saturation,
    }
}
/// `raw` with the pointer held at `origin` for `DETENT` pixels of travel where a drag that
/// started at `from` reaches it, given the value change per pixel `unit`.
fn detent(raw: f64, from: f64, origin: f64, unit: f64) -> f64 {
    let travel = (raw - origin) / unit;
    let side = if (from - origin).abs() < 1e-9 {
        0.0
    } else {
        (from - origin).signum()
    };
    let held = if side != 0.0 && travel * side >= 0.0 {
        travel
    } else if travel.abs() <= DETENT {
        0.0
    } else {
        travel - DETENT * travel.signum()
    };
    origin + held * unit
}
fn lerp_rect(from: hud::Rect, to: hud::Rect, t: f64) -> hud::Rect {
    let t = t as f32;
    let mix = |a: f32, b: f32| a + (b - a) * t;
    (
        mix(from.0, to.0),
        mix(from.1, to.1),
        mix(from.2, to.2),
        mix(from.3, to.3),
    )
}
impl Editor {
    pub(super) fn cropping(&self) -> bool {
        self.tool == Tool::Crop
    }
    /// The crop box in whole pixels.
    fn crop_box(&self) -> Rect {
        let (w, h) = self.history.current.oriented(self.size);
        let [x0, y0, x1, y1] = self.crop.map(|v| v.round() as u32);
        let (x0, y0) = (x0.min(w.saturating_sub(1)), y0.min(h.saturating_sub(1)));
        (
            x0,
            y0,
            x1.saturating_sub(x0).max(1),
            y1.saturating_sub(y0).max(1),
        )
    }
    /// The edits with the crop box being dragged applied.
    pub(super) fn live(&self) -> EditState {
        let mut state = self.history.current;
        if self.cropping() {
            state.set_crop(self.size, Some(self.crop_box()));
        }
        state
    }
    fn load_crop(&mut self) {
        let (w, h) = self.image_size();
        self.crop = self
            .history
            .current
            .crop
            .map_or([0.0, 0.0, w, h], |(x, y, cw, ch)| {
                [x, y, x + cw, y + ch].map(f64::from)
            });
    }
    /// Records the crop box as an edit.
    fn commit_crop(&mut self) {
        let (rect, size) = (self.crop_box(), self.size);
        self.history.change(|s| s.set_crop(size, Some(rect)));
        self.load_crop();
    }
    /// The status of a running background removal, with download progress.
    pub(super) fn cut_status(&self) -> Option<(String, Option<f32>)> {
        Some(match self.cutting.as_ref()?.load(Ordering::Relaxed) {
            REMOVING => ("Removing background…".into(), None),
            percent => (
                format!("Downloading RMBG-1.4 {percent}%"),
                Some(percent as f32 / 100.0),
            ),
        })
    }
    fn key(&self) -> Key {
        (self.history.current, self.export)
    }
    fn compressing(&self) -> bool {
        self.export.format.is_none() && self.history.current.is_identity()
    }
    fn source_format(&self) -> Option<Format> {
        self.doc.loaded().and_then(|o| o.format)
    }
    pub(super) fn lossy(&self) -> Lossy {
        use Format::*;
        if self.compressing() {
            return match self.source_format() {
                Some(Png | Jpeg | WebP | Avif | Jxl) => Lossy::Choice,
                _ => Lossy::Never,
            };
        }
        match format(self.key(), self.source_format()) {
            Jpeg => Lossy::Always,
            WebP | Avif | Jxl => Lossy::Choice,
            _ => Lossy::Never,
        }
    }
    /// Whether overwriting is possible, or `None` without a file on disk.
    pub(super) fn can_overwrite(&self) -> Option<bool> {
        self.doc.source.path()?;
        let source = self.source_format();
        Some(source.is_some_and(|s| format(self.key(), source) == s))
    }
    pub(super) fn estimate_text(&self) -> String {
        match &self.estimate {
            Some((key, result)) if *key == self.key() => match result {
                Ok(Estimate {
                    before,
                    after: Some(after),
                }) => format!("{} → {}", size(*before), size(after.len())),
                Ok(_) => "Already optimal".into(),
                // The dock leaves room for about this much.
                Err(error) if error.chars().count() > 24 => {
                    format!("{}…", error.chars().take(23).collect::<String>())
                }
                Err(error) => error.clone(),
            },
            _ => "…".into(),
        }
    }
    /// The output size as a percent of the cropped size, measured along its longer side.
    fn percent(&self) -> f64 {
        let live = self.live();
        let ((cw, ch), (ow, oh)) = (live.cropped(self.size), live.output(self.size));
        let (from, to) = if cw >= ch { (cw, ow) } else { (ch, oh) };
        f64::from(to) * 100.0 / f64::from(from)
    }
    fn image_size(&self) -> (f64, f64) {
        let (w, h) = self.history.current.oriented(self.size);
        (f64::from(w), f64::from(h))
    }
    /// Whether there are edits that were not saved.
    pub(super) fn unsaved(&self) -> bool {
        !self.history.current.is_identity() && self.saved != Some(self.history.current)
    }
    pub(super) fn revertable(&self) -> bool {
        !self.history.current.is_identity() || self.confirm || self.cutting.is_some()
    }
    pub(super) fn dragging_slider(&self) -> Option<Slider> {
        match self.drag {
            Some(Drag::Slider { slider, .. }) => Some(slider),
            _ => None,
        }
    }
    pub(super) fn slider_enabled(&self, slider: Slider) -> bool {
        slider != Slider::Quality
            || match self.lossy() {
                Lossy::Always => true,
                Lossy::Choice => self.export.lossy,
                Lossy::Never => false,
            }
    }
    /// The slider the arrow keys and the wheel change on the current tab.
    fn tab_slider(&self) -> Option<Slider> {
        let slider = match self.tool {
            Tool::Adjust => Slider::Tone,
            Tool::Crop => Slider::Straighten,
            Tool::Resize => Slider::Scale,
            Tool::Export if !self.menu => Slider::Quality,
            _ => return None,
        };
        self.slider_enabled(slider).then_some(slider)
    }
    pub(super) fn value(&self, slider: Slider) -> f64 {
        let state = self.history.current;
        match slider {
            Slider::Tone => f64::from(*tone(&mut { state }, self.tone)),
            Slider::Straighten => f64::from(state.straighten()) / 10.0,
            Slider::Scale => self.percent(),
            Slider::Quality => f64::from(self.export.quality),
        }
    }
    /// The edits with `slider` at `value`, setting the quality directly.
    fn with_value(&mut self, slider: Slider, value: f64) -> EditState {
        let mut state = self.history.current;
        match slider {
            Slider::Tone => *tone(&mut state, self.tone) = value.round() as i8,
            Slider::Straighten => {
                let base = state.rotate - state.straighten();
                state.set_rotate(self.size, base + (value * 10.0).round() as i16);
            }
            // The resize records the crop box it is relative to.
            Slider::Scale if (value - self.percent()).abs() >= 0.5 => {
                let live = self.live();
                let resize = percent_size(&live, self.size, value);
                state = EditState { resize, ..live };
            }
            Slider::Scale => {}
            Slider::Quality => self.export.quality = value.round() as u8,
        }
        state
    }
    /// Changes the edits by `edit` as part of a run of steps that undo together.
    fn step(&mut self, key: Step, edit: impl FnOnce(&mut Self) -> EditState) {
        let now = Instant::now();
        let fresh = self
            .stepping
            .is_none_or(|(k, at)| k != key || now - at > Duration::from_secs(1));
        let state = edit(self);
        self.stepping = Some((key, now));
        if state != self.history.current {
            if fresh {
                self.history.checkpoint();
            }
            self.history.current = state;
        }
    }
    /// The crop aspect ratio in frame pixels.
    fn ratio(&self) -> Option<f64> {
        let (w, h) = self.image_size();
        match self.aspect {
            Aspect::Free => None,
            Aspect::Original => Some(w / h),
            // Ratios follow the orientation of the frame.
            Aspect::Ratio(a, b) if h > w => Some(f64::from(b) / f64::from(a)),
            Aspect::Ratio(a, b) => Some(f64::from(a) / f64::from(b)),
        }
    }
    /// Advances transitions, returning whether the image and the dock need redrawing.
    fn tick(&mut self) -> (bool, bool) {
        let previewing = self.previewing;
        let mut image = false;
        let mut advance = |anim: &mut Anim| {
            if anim.start.is_none() && !previewing {
                anim.start = Some(Instant::now());
            }
            image |= anim.start.is_some();
            anim.done()
        };
        if self.refit.as_mut().is_some_and(|(a, _)| advance(a)) {
            self.refit = None;
        }
        if self.turning.as_mut().is_some_and(|t| advance(&mut t.anim)) {
            self.turning = None;
        }
        if self.settle.as_mut().is_some_and(|(a, _)| advance(a)) {
            self.settle = None;
        }
        let mut dock = self.slide.is_some();
        if self.slide.is_some_and(|(a, _)| a.done()) {
            self.slide = None;
        }
        let now = Instant::now();
        if self.hover.is_some() && !self.tip && now >= self.hover_since + TIP {
            (self.tip, dock) = (true, true);
        }
        if self.armed.is_some_and(|until| until <= now) {
            (self.armed, dock) = (None, true);
        }
        (image, dock)
    }
    /// When a tooltip or an armed overwrite next changes.
    pub(super) fn deadline(&self) -> Option<Instant> {
        let tip = (self.hover.is_some() && !self.tip).then(|| self.hover_since + TIP);
        tip.into_iter().chain(self.armed).min()
    }
}
/// How long the pointer rests on a control before its tooltip shows.
const TIP: Duration = Duration::from_millis(600);

impl Pin {
    pub(super) fn editing(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.active)
    }
    pub(super) fn cutting(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.cutting.is_some())
    }
    /// Marks the image and the dock for redrawing.
    fn dirty(&mut self) {
        (self.redraw, self.dock_redraw) = (true, true);
        self.title();
    }
    /// The dock card as its left edge, top and width in window coordinates.
    pub(super) fn card(&self) -> (i32, i32, i32) {
        let width = hud::card_width(self.bounds.0);
        ((self.size.0 - width) / 2, self.size.1 + hud::GAP, width)
    }
    /// The window position of the dock surface, which leaves room for the shadow and tooltips.
    pub(super) fn dock_origin(&self) -> (i32, i32) {
        let (x, y, _) = self.card();
        (x - hud::SIDE, y - hud::BAND)
    }
    /// Size of what the pin shows, after edits.
    pub(super) fn content(&self) -> (u32, u32) {
        match self.editor.as_deref() {
            Some(e) => e.history.current.output(self.source.size),
            None => self.source.size,
        }
    }
    fn buffer_size(&self) -> (i32, i32) {
        (self.size.0 * self.scale, self.size.1 * self.scale)
    }
    /// Buffer pixels an image of `size` fills at `zoom`, centered in the window.
    fn centered(&self, size: (u32, u32), zoom: f64) -> (i32, i32, i32, i32) {
        let (bw, bh) = self.buffer_size();
        let (w, h) = scaled(size, zoom);
        ((bw - w) / 2, (bh - h) / 2, w, h)
    }
    /// Buffer pixels the content fills in edit mode, before transitions.
    fn content_target(&self, editor: &Editor) -> (i32, i32, i32, i32) {
        let content = if editor.comparing {
            editor.size
        } else {
            self.content()
        };
        self.centered(content, fit_in(content, self.buffer_size(), 1.0))
    }
    /// `target` buffer pixels partway through a tab switch transition.
    fn refit(&self, editor: &Editor, target: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        let Some((anim, from)) = editor.refit.filter(|_| !editor.comparing) else {
            return target;
        };
        let px = self.scale as f32;
        let to = (
            target.0 as f32,
            target.1 as f32,
            target.2 as f32,
            target.3 as f32,
        );
        let from = (from.0 * px, from.1 * px, from.2 * px, from.3 * px);
        let (x, y, w, h) = lerp_rect(from, to, anim.eased());
        let (x, y) = (x.round() as i32, y.round() as i32);
        (x, y, (w.round() as i32).max(1), (h.round() as i32).max(1))
    }
    /// Buffer pixels the content fills, centered in the window with an editor.
    fn content_px(&self) -> (i32, i32, i32, i32) {
        match self.editor.as_deref() {
            Some(editor) => self.refit(editor, self.content_target(editor)),
            None => (0, 0, self.buffer_size().0, self.buffer_size().1),
        }
    }
    /// The crop view fitting the frame inside the window less a margin, in whole buffer pixels
    /// so quarter turns show the base pixel for pixel.
    fn stage_target(&self, editor: &Editor) -> Stage {
        let frame @ (fw, fh) = editor.image_size();
        let px = f64::from(self.scale);
        let (bw, bh) = self.buffer_size();
        let (bw, bh) = (f64::from(bw), f64::from(bh));
        let margin = (INSET * px).min(bw / 4.0).min(bh / 4.0);
        let s = ((bw - 2.0 * margin) / fw).min((bh - 2.0 * margin) / fh);
        let (w, h) = ((fw * s).round().max(1.0), (fh * s).round().max(1.0));
        let (x, y) = (((bw - w) / 2.0).floor(), ((bh - h) / 2.0).floor());
        Stage {
            scale: (w / fw / px, h / fh / px),
            offset: (x / px, y / px),
            frame,
        }
    }
    /// The crop view, which shows the frame with the straightened image around it.
    pub(super) fn stage(&self) -> Option<Stage> {
        let editor = (self.editor.as_deref()).filter(|e| e.cropping() && !e.comparing)?;
        let target = self.stage_target(editor);
        let Some((anim, from)) = editor.refit else {
            return Some(target);
        };
        // The transition starts with the crop box where the image was.
        let [x0, y0, x1, y1] = editor.crop;
        let scale = (f64::from(from.2) / (x1 - x0), f64::from(from.3) / (y1 - y0));
        let offset = (
            f64::from(from.0) - x0 * scale.0,
            f64::from(from.1) - y0 * scale.1,
        );
        let t = anim.eased();
        let mix = |a: f64, b: f64| a + (b - a) * t;
        Some(Stage {
            scale: (mix(scale.0, target.scale.0), mix(scale.1, target.scale.1)),
            offset: (
                mix(offset.0, target.offset.0),
                mix(offset.1, target.offset.1),
            ),
            frame: target.frame,
        })
    }
    /// The edits and buffer size of the preview the editor shows.
    fn preview_spec(&self, editor: &Editor) -> (EditState, (u32, u32)) {
        let (state, size) = (editor.history.current, editor.size);
        let buffer = self.buffer_size();
        let fitted = |size: (u32, u32), zoom: f64| {
            let (w, h) = scaled(size, zoom);
            (w as u32, h as u32)
        };
        if editor.comparing {
            return (
                EditState::default(),
                fitted(size, fit_in(size, buffer, 1.0)),
            );
        }
        match editor.tool {
            Tool::Resize if editor.active => {
                let cropped = state.cropped(size);
                let state = EditState {
                    resize: None,
                    ..state
                };
                (state, fitted(cropped, fit_in(cropped, buffer, 1.0)))
            }
            // The crop view rotates the source while composing, which keeps dragging the
            // rotation free of renders.
            Tool::Crop => {
                let source = EditState {
                    cutout: state.cutout,
                    brightness: state.brightness,
                    contrast: state.contrast,
                    saturation: state.saturation,
                    ..EditState::default()
                };
                let stage = self.stage_target(editor);
                let px = f64::from(self.scale);
                let (w, h) = (
                    (stage.frame.0 * stage.scale.0 * px).round() as u32,
                    (stage.frame.1 * stage.scale.1 * px).round() as u32,
                );
                if state.straighten() == 0 {
                    // Sides of the quarter turned image round the same way as in the stage.
                    return (
                        source,
                        if state.turns() % 2 == 1 {
                            (h, w)
                        } else {
                            (w, h)
                        },
                    );
                }
                // Straightening enlarges the source, so it renders denser in coarse steps.
                let base = stage.scale.0 * px;
                let zoom = (state.zoom(state.oriented(size)) * 4.0).ceil() / 4.0;
                (source, fitted(size, base * zoom.min((1.0 / base).max(1.0))))
            }
            _ => {
                let (_, _, w, h) = self.content_target(editor);
                (state, (w as u32, h as u32))
            }
        }
    }
    /// Buffer pixels the image fills while the resize tab stretches it.
    fn scale_px(&self) -> Option<(i32, i32, i32, i32)> {
        let editor = (self.editor.as_deref())
            .filter(|e| e.active && e.tool == Tool::Resize && !e.comparing)?;
        let px = f64::from(self.scale);
        if let Some(Drag::Scale { shown, .. }) = editor.drag {
            let [l, t, r, b] = shown.map(|v| (v * px).round() as i32);
            return Some((l, t, (r - l).max(1), (b - t).max(1)));
        }
        let state = editor.history.current;
        let (cropped, output) = (state.cropped(editor.size), state.output(editor.size));
        let buffer = self.buffer_size();
        // Shrinking shows against the unscaled size, while growing keeps the image in view.
        let zoom = fit_in(cropped, buffer, 1.0).min(fit_in(output, buffer, 1.0));
        let target = self.centered(output, zoom);
        if let Some((anim, from)) = editor.settle {
            let px = px as f32;
            let to = (
                target.0 as f32,
                target.1 as f32,
                target.2 as f32,
                target.3 as f32,
            );
            let from = (from.0 * px, from.1 * px, from.2 * px, from.3 * px);
            let (x, y, w, h) = lerp_rect(from, to, anim.eased());
            return Some((
                x.round() as i32,
                y.round() as i32,
                w.round().max(1.0) as i32,
                h.round().max(1.0) as i32,
            ));
        }
        Some(self.refit(editor, target))
    }
    /// The stretched image in window coordinates while the resize tab scales it.
    pub(super) fn scale_rect(&self) -> Option<hud::Rect> {
        let (x, y, w, h) = self.scale_px()?;
        let scale = self.scale as f32;
        Some((
            x as f32 / scale,
            y as f32 / scale,
            w as f32 / scale,
            h as f32 / scale,
        ))
    }
    /// The image as the editor shows it, in window coordinates.
    fn image_rect(&self) -> hud::Rect {
        if let Some(stage) = self.stage() {
            return stage.whole();
        }
        let (x, y, w, h) = self.scale_px().unwrap_or_else(|| self.content_px());
        let scale = self.scale as f32;
        (
            x as f32 / scale,
            y as f32 / scale,
            w as f32 / scale,
            h as f32 / scale,
        )
    }
    /// Where base pixels of `size` land in the buffer, as `[a, b, c, d, e, f]` mapping
    /// `(x, y)` to `(a x + c y + e, b x + d y + f)`. An editor waiting for a preview of the
    /// current edits returns `None` to keep the last image in place.
    pub(super) fn placement(&self, size: (i32, i32)) -> Option<[f64; 6]> {
        let (w, h) = (f64::from(size.0), f64::from(size.1));
        let Some(editor) = self.editor.as_deref() else {
            let [sx, sy, sw, sh] = self.source_rect().unwrap_or([0.0, 0.0, w, h]);
            let (bw, bh) = self.buffer_size();
            let (fx, fy) = (f64::from(bw) / sw, f64::from(bh) / sh);
            return Some([fx, 0.0, 0.0, fy, -sx * fx, -sy * fy]);
        };
        let (based, target) = (editor.based?, self.preview_spec(editor).0);
        let matrix = if let Some(stage) = self.stage() {
            if based.geometry() != target.geometry() {
                return None;
            }
            let m = editor.history.current.frame_map(editor.size);
            let (gx, gy) = (f64::from(editor.size.0) / w, f64::from(editor.size.1) / h);
            let px = f64::from(self.scale);
            let (sx, sy) = (stage.scale.0 * px, stage.scale.1 * px);
            [
                sx * m[0] * gx,
                sy * m[1] * gx,
                sx * m[2] * gy,
                sy * m[3] * gy,
                sx * m[4] + stage.offset.0 * px,
                sy * m[5] + stage.offset.1 * px,
            ]
        } else {
            // Flips show at once by mirroring the last preview.
            let (mh, mv) = mirror(based, target, editor.size)?;
            let (x, y, rw, rh) = self.scale_px().unwrap_or_else(|| self.content_px());
            let (x, y, rw, rh) = (f64::from(x), f64::from(y), f64::from(rw), f64::from(rh));
            let (a, e) = if mh { (-rw / w, x + rw) } else { (rw / w, x) };
            let (d, f) = if mv { (-rh / h, y + rh) } else { (rh / h, y) };
            [a, 0.0, 0.0, d, e, f]
        };
        let Some(turning) = editor.turning.filter(|_| !editor.comparing) else {
            return Some(matrix);
        };
        // A quarter turn eases in from the previous orientation around the window center.
        let t = turning.anim.eased();
        let (sin, cos) = (turning.angle * (1.0 - t)).sin_cos();
        let k = turning.scale + (1.0 - turning.scale) * t;
        let (a, b, c, d) = (k * cos, k * sin, -k * sin, k * cos);
        let (bw, bh) = self.buffer_size();
        let (cx, cy) = (f64::from(bw) / 2.0, f64::from(bh) / 2.0);
        let (e, f) = (cx - a * cx - c * cy, cy - b * cx - d * cy);
        let [ma, mb, mc, md, me, mf] = matrix;
        Some([
            a * ma + c * mb,
            b * ma + d * mb,
            a * mc + c * md,
            b * mc + d * md,
            a * me + c * mf + e,
            b * me + d * mf + f,
        ])
    }
    /// The crop box in window coordinates while cropping.
    pub(super) fn crop_rect(&self) -> Option<hud::Rect> {
        Some(self.stage()?.rect(self.editor.as_deref()?.crop))
    }
    /// The crop box with what the overlay shows around it.
    pub(super) fn crop_view(&self) -> Option<hud::CropView> {
        let editor = self.editor.as_deref()?;
        let rect = self.crop_rect()?;
        let grabbed = match editor.drag {
            Some(Drag::Crop { handle, .. }) => Some(handle),
            _ => None,
        };
        let (_, _, w, h) = editor.crop_box();
        Some(hud::CropView {
            rect,
            dragging: grabbed.is_some(),
            straightening: editor.dragging_slider() == Some(Slider::Straighten),
            hover: editor.crop_hover,
            grabbed,
            size: (w, h),
            angle: editor.value(Slider::Straighten),
        })
    }
    /// Shrinks the window around the edited content as edit mode showed it.
    fn fit_window(&mut self) {
        self.zoom = self.fit_in(self.size, 1.0);
        self.size_to_zoom();
        self.inspect = false;
        self.resized();
    }
    fn resized(&mut self) {
        self.constraints();
        self.redraw |= self.buffer.is_some();
        self.invalidate();
    }
    /// Leaves edit mode, dropping the editor when nothing was edited.
    fn exit_edit(&mut self) {
        self.cancel_drag();
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        if editor.cropping() {
            editor.tool = editor.back;
        }
        editor.active = false;
        (editor.hover, editor.pressed, editor.crop_hover, editor.tip) = (None, None, None, false);
        (editor.confirm, editor.comparing, editor.menu, editor.armed) = (false, false, false, None);
        (editor.refit, editor.turning, editor.settle, editor.slide) = (None, None, None, None);
        let unsaved = editor.unsaved();
        if editor.history.current.is_identity() {
            self.close_editor();
        } else {
            self.fit_window();
        }
        if unsaved {
            self.toast = Some((
                "Edits kept, not saved (Ctrl+S)".into(),
                Instant::now() + Duration::from_secs(3),
            ));
        }
        self.dirty();
    }
    /// Discards the editor and restores the view from before editing.
    pub(super) fn close_editor(&mut self) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        (self.zoom, self.size, self.inspect, self.center) = editor.restore;
        self.redraw = true;
        self.resized();
        self.title();
    }
    /// Switches tabs, sliding the image from where the previous tab showed it.
    fn set_tab(&mut self, next: Tool) {
        if self.editor.as_deref().is_none_or(|e| e.tool == next) {
            return;
        }
        self.finish_drag();
        let from = self.crop_rect().unwrap_or_else(|| self.image_rect());
        let editor = self.editor.as_deref_mut().unwrap();
        let class = |tool: Tool| match tool {
            Tool::Crop | Tool::Resize => tool,
            _ => Tool::Adjust,
        };
        if class(editor.tool) != class(next) {
            editor.refit = Some((Anim::waiting(160), from));
        }
        if !editor.cropping() {
            editor.back = editor.tool;
        }
        editor.slide = Some((Anim::now(140), editor.tool));
        (editor.confirm, editor.menu, editor.armed, editor.settle) = (false, false, None, None);
        editor.tool = next;
        if next == Tool::Crop {
            editor.load_crop();
        }
        self.dirty();
    }
    /// Applies one undoable edit.
    fn change(&mut self, edit: impl FnOnce(&mut EditState, (u32, u32))) {
        self.finish_drag();
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        let size = editor.size;
        editor.history.change(|s| edit(s, size));
        editor.stepping = None;
        editor.load_crop();
        self.dirty();
    }
    fn history(&mut self, step: fn(&mut History) -> bool) {
        self.cancel_drag();
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        step(&mut editor.history);
        editor.stepping = None;
        editor.load_crop();
        self.dirty();
    }
    /// Turns a quarter, easing in from the previous orientation.
    fn turn(&mut self, clockwise: bool) {
        let old = self.image_rect();
        self.change(|s, size| s.turn(size, clockwise));
        let new = self.image_rect();
        if let Some(editor) = self.editor.as_deref_mut() {
            editor.turning = Some(Turning {
                anim: Anim::waiting(200),
                angle: if clockwise { -FRAC_PI_2 } else { FRAC_PI_2 },
                scale: f64::from(old.2 / new.3 + old.3 / new.2) / 2.0,
            });
        }
    }
    /// Sets the crop box to the largest one of the aspect ratio around the current one.
    fn set_aspect(&mut self, aspect: Aspect) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        editor.aspect = aspect;
        let Some(ratio) = editor.ratio() else {
            return self.dirty();
        };
        let (fw, fh) = editor.image_size();
        let (w, h) = if fw / fh > ratio {
            (fh * ratio, fh)
        } else {
            (fw, fw / ratio)
        };
        let [x0, y0, x1, y1] = editor.crop;
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let x = (cx - w / 2.0).clamp(0.0, fw - w);
        let y = (cy - h / 2.0).clamp(0.0, fh - h);
        editor.crop = [x, y, x + w, y + h];
        editor.commit_crop();
        editor.stepping = None;
        self.dirty();
    }
    fn control(&mut self, control: Control) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        match control {
            Control::Tab(Tool::Crop) if editor.cropping() => {
                let back = editor.back;
                self.set_tab(back)
            }
            Control::Tab(tab) => self.set_tab(tab),
            Control::Turn(clockwise) => self.turn(clockwise),
            Control::FlipH => self.change(|s, size| s.flip(size, true)),
            Control::FlipV => self.change(|s, size| s.flip(size, false)),
            Control::Aspect(aspect) => self.set_aspect(aspect),
            Control::Param(index) => editor.tone = index,
            Control::Preset(percent) => {
                let live = editor.live();
                let resize = percent_size(&live, editor.size, f64::from(percent));
                self.change(|s, _| s.resize = resize);
            }
            Control::Lock => editor.lock = !editor.lock,
            Control::Cancel => editor.confirm = false,
            Control::Revert => {
                (editor.cutting, editor.confirm) = (None, false);
                self.history(History::reset);
            }
            Control::Done => self.exit_edit(),
            Control::Menu => editor.menu = !editor.menu,
            Control::Format(format) => {
                (editor.export.format, editor.menu, editor.armed) = (format, false, None);
            }
            Control::Lossy(lossy) => editor.export.lossy = lossy,
            Control::Keep => editor.export.keep = !editor.export.keep,
            Control::Slider(_)
            | Control::Compare
            | Control::Cutout
            | Control::Download
            | Control::Save
            | Control::Overwrite => {}
        }
        self.dirty();
    }
    /// Commits a crop box being dragged and ends other drags where they are.
    fn finish_drag(&mut self) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        if let Some(Drag::Crop { .. }) = editor.drag.take() {
            editor.commit_crop();
        }
    }
    /// Ends a drag, restoring what it changed.
    fn cancel_drag(&mut self) -> bool {
        let Some(editor) = self.editor.as_deref_mut() else {
            return false;
        };
        let Some(drag) = editor.drag.take() else {
            return false;
        };
        match drag {
            Drag::Slider {
                pending, quality, ..
            } => {
                if !pending {
                    editor.history.rollback();
                }
                editor.export.quality = quality;
            }
            Drag::Scale { pending, .. } if !pending => editor.history.rollback(),
            _ => {}
        }
        editor.load_crop();
        self.dirty();
        true
    }
    /// Starts dragging a crop or stretch handle at window `position`, returning whether the
    /// image took the press.
    fn grab(&mut self, position: (f64, f64)) -> bool {
        let point = (position.0 as f32, position.1 as f32);
        if let Some(rect @ (x, y, w, h)) = self.scale_rect() {
            let Some(handle) = hud::crop_handle(rect, point).filter(|&h| h != (0, 0)) else {
                return false;
            };
            let editor = self.editor.as_deref_mut().unwrap();
            let start = editor.history.current;
            let (ow, oh) = start.output(editor.size);
            let rect = [x, y, x + w, y + h].map(f64::from);
            editor.settle = None;
            editor.drag = Some(Drag::Scale {
                handle,
                from: position,
                start,
                rect,
                per: (f64::from(w) / f64::from(ow), f64::from(h) / f64::from(oh)),
                pending: true,
                shown: rect,
            });
            self.dirty();
            return true;
        }
        let (Some(stage), Some(crop)) = (self.stage(), self.crop_rect()) else {
            return false;
        };
        let handle = hud::crop_handle(crop, point);
        if handle.is_none() && !hud::contains(stage.whole(), point) {
            return false;
        }
        let editor = self.editor.as_deref_mut().unwrap();
        editor.drag = Some(Drag::Crop {
            handle,
            from: stage.point(position),
            start: editor.crop,
            min: stage.min(),
        });
        self.redraw = true;
        true
    }
    /// Stretches the image toward window `position`, flipping it where the grabbed edge
    /// crosses the opposite one.
    fn stretch(&mut self, (px, py): (f64, f64)) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        let Some(Drag::Scale {
            handle: (hx, hy),
            from,
            start,
            rect: [x0, y0, x1, y1],
            per,
            pending,
            ..
        }) = editor.drag
        else {
            return;
        };
        let (sw, sh) = (x1 - x0, y1 - y0);
        let mut w = sw + f64::from(hx) * (px - from.0);
        let mut h = sh + f64::from(hy) * (py - from.1);
        let size = editor.size;
        let (cropped, before) = (start.cropped(size), start.output(size));
        // Corners, and edges with the aspect locked, keep the aspect ratio of the press,
        // clamping the shared scale factor.
        let proportional = (hx != 0 && hy != 0) || editor.lock;
        if proportional {
            let max = (f64::from(cropped.0 * 2) / f64::from(before.0))
                .min(f64::from(cropped.1 * 2) / f64::from(before.1));
            let factor = match (hx, hy) {
                (0, _) => (h / sh).abs(),
                (_, 0) => (w / sw).abs(),
                _ => (w / sw).abs().max((h / sh).abs()),
            }
            .min(max);
            let sign = |v: f64, held: i8| if held == 0 { 1.0 } else { v.signum() };
            (w, h) = (factor * sw * sign(w, hx), factor * sh * sign(h, hy));
        }
        // Each side reaches up to twice the cropped size, the slider maximum.
        let side = |shown: f64, per: f64, held: i8, before: u32, cropped: u32| {
            if held == 0 && !proportional {
                before
            } else {
                ((shown.abs() / per).round() as u32).clamp(1, cropped * 2)
            }
        };
        let resize = (
            side(w, per.0, hx, before.0, cropped.0),
            side(h, per.1, hy, before.1, cropped.1),
        );
        let mut state = start;
        if w < 0.0 {
            state.flip(size, true);
        }
        if h < 0.0 {
            state.flip(size, false);
        }
        state.resize = (resize != cropped).then_some(resize);
        // The image stays against the edges the pointer does not hold, or centered on them.
        let span = |low: f64, high: f64, held: i8, signed: f64, length: f64| match held {
            1 if signed < 0.0 => (low - length, low),
            1 => (low, low + length),
            -1 if signed < 0.0 => (high, high + length),
            -1 => (high - length, high),
            _ => {
                let middle = (low + high) / 2.0;
                (middle - length / 2.0, middle + length / 2.0)
            }
        };
        let (l, r) = span(x0, x1, hx, w, f64::from(resize.0) * per.0);
        let (t, b) = span(y0, y1, hy, h, f64::from(resize.1) * per.1);
        let mut pending = pending;
        if state != editor.history.current {
            // A drag is one undo step, recorded once it changes something.
            if pending {
                editor.history.checkpoint();
                pending = false;
            }
            editor.history.current = state;
            editor.load_crop();
        }
        editor.drag = Some(Drag::Scale {
            handle: (hx, hy),
            from,
            start,
            rect: [x0, y0, x1, y1],
            per,
            pending,
            shown: [l, t, r, b],
        });
        self.dirty();
    }
    /// Sets the dragged slider from the pointer, relative to where the drag started.
    fn slide(&mut self, pointer: f32, fine: bool) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        let Some(Drag::Slider {
            slider,
            rect,
            mut origin,
            mut from,
            fine: was_fine,
            mut moved,
            mut pending,
            quality,
        }) = editor.drag
        else {
            return;
        };
        // Switching precision mid-drag continues from the current value.
        if fine != was_fine {
            (origin, from) = (pointer, editor.value(slider));
        }
        let dx = f64::from(pointer - origin);
        moved |= dx.abs() >= 3.0;
        if moved {
            let (low, high) = slider.range();
            let usable = f64::from(rect.2 - 2.0 * hud::RULER_PAD);
            let unit = (high - low) / usable * if fine { 0.1 } else { 1.0 };
            let value = detent(from + dx * unit, from, slider.origin(), unit);
            let state = editor.with_value(slider, slider.quantize(value));
            if state != editor.history.current {
                // A drag is one undo step, recorded once it changes something.
                if pending {
                    editor.history.checkpoint();
                    pending = false;
                }
                editor.history.current = state;
            }
        }
        editor.drag = Some(Drag::Slider {
            slider,
            rect,
            origin,
            from,
            fine,
            moved,
            pending,
            quality,
        });
        self.dirty();
    }
    /// Sets `slider` to the value under `pointer`, as a click without dragging does.
    fn jump(&mut self, slider: Slider, rect: hud::Rect, pointer: f32, pending: bool) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        let (low, high) = slider.range();
        let usable = f64::from(rect.2 - 2.0 * hud::RULER_PAD);
        let fraction = (f64::from(pointer - rect.0 - hud::RULER_PAD) / usable).clamp(0.0, 1.0);
        let mut value = low + fraction * (high - low);
        if ((value - slider.origin()) / (high - low) * usable).abs() < DETENT {
            value = slider.origin();
        }
        let state = editor.with_value(slider, slider.quantize(value));
        if state != editor.history.current {
            if pending {
                editor.history.checkpoint();
            }
            editor.history.current = state;
        }
        self.dirty();
    }
    /// Steps `slider` by `steps` of its unit, or ten times that with `coarse`.
    fn step_slider(&mut self, slider: Slider, steps: i32, coarse: bool) {
        let Some(editor) = self
            .editor
            .as_deref_mut()
            .filter(|e| e.slider_enabled(slider))
        else {
            return;
        };
        let delta = f64::from(steps) * slider.step() * if coarse { 10.0 } else { 1.0 };
        let value = slider.quantize(editor.value(slider) + delta);
        editor.step(Step::Slider(slider), |e| e.with_value(slider, value));
        self.dirty();
    }
    /// Moves the crop box by whole frame pixels.
    fn nudge(&mut self, (dx, dy): (i32, i32)) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        let (fw, fh) = editor.image_size();
        let [x0, y0, x1, y1] = editor.crop;
        let dx = f64::from(dx).clamp(-x0, fw - x1);
        let dy = f64::from(dy).clamp(-y0, fh - y1);
        editor.crop = [x0 + dx, y0 + dy, x1 + dx, y1 + dy];
        let (rect, size) = (editor.crop_box(), editor.size);
        editor.step(Step::Nudge, |e| {
            let mut state = e.history.current;
            state.set_crop(size, Some(rect));
            state
        });
        editor.load_crop();
        self.dirty();
    }
}

/// Resizes the crop box `start` by the pointer movement `(dx, dy)` from `handle`, keeping it
/// inside the frame, at least `min` in size, at `ratio` when given and centered with `center`.
fn resize_box(
    start: [f64; 4],
    (hx, hy): (i8, i8),
    (dx, dy): (f64, f64),
    (fw, fh): (f64, f64),
    min: (f64, f64),
    ratio: Option<f64>,
    center: bool,
) -> [f64; 4] {
    let [x0, y0, x1, y1] = start;
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    // The size along an axis the pointer drags and the most the frame leaves for it.
    let axis = |held: i8, low: f64, high: f64, mid: f64, delta: f64, size: f64| match (held, center)
    {
        (0, _) => (high - low, 2.0 * mid.min(size - mid)),
        (_, true) => (
            high - low + 2.0 * f64::from(held) * delta,
            2.0 * mid.min(size - mid),
        ),
        (1, false) => (high - low + delta, size - low),
        _ => (high - low - delta, high),
    };
    let (mut w, max_w) = axis(hx, x0, x1, cx, dx, fw);
    let (mut h, max_h) = axis(hy, y0, y1, cy, dy, fh);
    // An undragged axis follows the ratio from its center.
    let max_w = if hx == 0 {
        2.0 * cx.min(fw - cx)
    } else {
        max_w
    };
    let max_h = if hy == 0 {
        2.0 * cy.min(fh - cy)
    } else {
        max_h
    };
    match ratio {
        Some(r) => {
            w = match (hx, hy) {
                (0, _) => h * r,
                (_, 0) => w,
                _ => w.max(h * r),
            };
            w = w.max(min.0).max(min.1 * r).min(max_w).min(max_h * r);
            h = w / r;
        }
        None => {
            if hx != 0 {
                w = w.clamp(min.0, max_w.max(min.0));
            }
            if hy != 0 {
                h = h.clamp(min.1, max_h.max(min.1));
            }
        }
    }
    let place = |held: i8, low: f64, high: f64, mid: f64, size: f64, constrained: bool| match (
        held, center,
    ) {
        (0, _) if !constrained => (low, high),
        (0, _) | (_, true) => (mid - size / 2.0, mid + size / 2.0),
        (1, false) => (low, low + size),
        _ => (high - size, high),
    };
    let (x0, x1) = place(hx, x0, x1, cx, w, ratio.is_some());
    let (y0, y1) = place(hy, y0, y1, cy, h, ratio.is_some());
    [x0.max(0.0), y0.max(0.0), x1.min(fw), y1.min(fh)]
}

/// Moves the crop box corners `start` as the pointer goes from `from` to `to`.
#[allow(clippy::too_many_arguments)]
fn drag_crop(
    handle: Option<(i8, i8)>,
    from: (f64, f64),
    start: [f64; 4],
    to: (f64, f64),
    frame @ (w, h): (f64, f64),
    min: (f64, f64),
    ratio: Option<f64>,
    center: bool,
) -> [f64; 4] {
    let [x0, y0, x1, y1] = start;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    match handle {
        // A click or a small slip keeps the previous box.
        None if dx.abs() < min.0 / 4.0 && dy.abs() < min.1 / 4.0 => start,
        // A new box grows from the press like a corner of an empty box.
        None => {
            let handle = (if dx < 0.0 { -1 } else { 1 }, if dy < 0.0 { -1 } else { 1 });
            let point = [from.0, from.1, from.0, from.1];
            resize_box(point, handle, (dx, dy), frame, min, ratio, center)
        }
        Some((0, 0)) => {
            let (dx, dy) = (dx.clamp(-x0, w - x1), dy.clamp(-y0, h - y1));
            [x0 + dx, y0 + dy, x1 + dx, y1 + dy]
        }
        Some(handle) => resize_box(start, handle, (dx, dy), frame, min, ratio, center),
    }
}

/// Starts previews and size estimates an editing pin needs.
pub(super) fn schedule(id: u64, pin: &mut Pin, worker: &Worker, swap: bool) {
    // Previews follow the edits and window, so the pin renders nothing else.
    if pin.work == Work::Render {
        pin.work = Work::Idle;
    }
    let Some(spec) = pin.editor.as_deref().map(|e| pin.preview_spec(e)) else {
        return;
    };
    let configured = pin.configured;
    let editor = pin.editor.as_deref_mut().unwrap();
    // The app polls while removal runs, so the status shows in the dock or, outside edit
    // mode, in a toast that outlives each poll but not the editor.
    if let Some(progress) = editor.cutting.as_ref().map(|p| p.load(Ordering::Relaxed)) {
        let changed = std::mem::replace(&mut editor.seen, progress) != progress;
        if editor.active {
            pin.dock_redraw |= changed;
        } else if let Some((text, _)) = editor.cut_status() {
            let changed = pin.toast.as_ref().is_none_or(|(t, _)| *t != text);
            pin.toast = Some((text, Instant::now() + Duration::from_secs(1)));
            pin.redraw |= changed;
        }
    }
    if configured && !editor.previewing && editor.requested != Some(spec) {
        let (doc, cache, serial) = (editor.doc.clone(), editor.cache.clone(), editor.serial);
        let (edit, size) = spec;
        editor.previewing = worker.spawn(move || {
            let result = preview(&doc, &cache, edit, size, swap).map_err(|e| e.to_string());
            Box::new(move |app: &mut App, qh: &QueueHandle<App>| {
                app.previewed(id, serial, edit, result, qh)
            })
        });
        if editor.previewing {
            editor.requested = Some(spec);
        }
    }
    if editor.active {
        let (image, dock) = editor.tick();
        pin.redraw |= image;
        pin.dock_redraw |= dock;
    }
    if editor.active
        && editor.tool == Tool::Export
        && !editor.estimating
        && editor
            .estimate
            .as_ref()
            .is_none_or(|(k, _)| *k != editor.key())
    {
        let (doc, key, serial) = (editor.doc.clone(), editor.key(), editor.serial);
        editor.estimating = worker.spawn(move || {
            let result = doc.get().and_then(|original| {
                let after = encode_with(&doc, key).map_err(|e| e.to_string())?;
                Ok(Estimate {
                    before: original.bytes.len(),
                    after: after.map(Arc::new),
                })
            });
            Box::new(move |app: &mut App, _: &QueueHandle<App>| {
                if let Some(pin) = app.pins.get_mut(&id)
                    && let Some(editor) = pin.editor.as_deref_mut()
                    && editor.serial == serial
                {
                    editor.estimating = false;
                    editor.estimate = Some((key, result));
                    pin.dock_redraw = true;
                }
            })
        });
    }
}

fn preview(
    doc: &Doc,
    cache: &Mutex<Option<Cached>>,
    edit: EditState,
    size: (u32, u32),
    swap: bool,
) -> crate::Result<Arc<Frame>> {
    let geometry = edit.geometry();
    let mut raster = {
        let mut cache = cache.lock().unwrap();
        match &*cache {
            Some((g, s, raster)) if (*g, *s) == (geometry, size) => raster.clone(),
            _ => {
                let raster = geometry.render(&*doc.raster(&edit)?, Some(size))?;
                *cache = Some((geometry, size, raster.clone()));
                raster
            }
        }
    };
    edit.tone(&mut raster);
    raster.convert_srgb()?;
    let image = image::RgbaImage::from_raw(raster.width, raster.height, raster.rgba)
        .ok_or("invalid preview size")?;
    Pixels::raster(image::DynamicImage::ImageRgba8(image))?.freeze(swap)
}

/// Encodes the edited image, compressing the source when nothing changes its pixels or format.
/// Returns `None` when compressing would not shrink it.
fn encode_with(doc: &Doc, (edit, export): Key) -> crate::Result<Option<Vec<u8>>> {
    let original = doc.get()?;
    if export.format.is_none() && edit.is_identity() {
        let options = CompressOptions {
            lossy: export.lossy,
            quality: export.quality,
            keep_metadata: export.keep,
        };
        return encode::compress(&original.bytes, &options);
    }
    let format = format((edit, export), original.format);
    let options = ConvertOptions {
        format,
        quality: export.quality,
        lossless: !export.lossy && format != Format::Jpeg,
        resize: None,
        background: [255; 3],
        keep_metadata: export.keep,
    };
    encode::convert(edit.apply(&*doc.raster(&edit)?)?, &options).map(Some)
}

struct Saved {
    path: PathBuf,
    before: usize,
    after: usize,
}

/// Writes next to the source, or to the pictures folder for stdin, without replacing files,
/// or replaces the source when `overwrite` is set.
fn save(
    doc: &Doc,
    key: Key,
    encoded: Option<Option<Arc<Vec<u8>>>>,
    overwrite: bool,
) -> crate::Result<Option<Saved>> {
    let original = doc.get()?;
    let encoded = match encoded {
        Some(encoded) => encoded,
        None => encode_with(doc, key)?.map(Arc::new),
    };
    let Some(bytes) = encoded else {
        return Ok(None);
    };
    let source = doc.source.path();
    let path = if overwrite {
        // Replacing the resolved file keeps a symlink pointing at the new contents.
        let target = std::fs::canonicalize(source.ok_or("there is no file to overwrite")?)?;
        write(Some(&target), &target, &bytes, true)?;
        target
    } else {
        let stamp = timestamp();
        let mut number = 1;
        loop {
            let path = sibling(source, original, key, &stamp, number)?;
            // Another writer or a dangling symlink can still take the name before the rename.
            if !path.try_exists()? {
                match write(source, &path, &bytes, false) {
                    Ok(()) => break path,
                    Err(e)
                        if e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) => {}
                    Err(e) => return Err(e),
                }
            }
            number += 1;
        }
    };
    Ok(Some(Saved {
        path,
        before: original.bytes.len(),
        after: bytes.len(),
    }))
}

fn sibling(
    source: Option<&Path>,
    original: &Original,
    (edit, export): Key,
    stamp: &str,
    number: u32,
) -> crate::Result<PathBuf> {
    let format = format((edit, export), original.format);
    let number = if number > 1 {
        format!("-{number}")
    } else {
        String::new()
    };
    let Some(source) = source else {
        let folder = pictures().ok_or("cannot find a folder to save in")?;
        return Ok(folder.join(format!("perch-{stamp}{number}.{}", format.extension())));
    };
    let extension = source.extension().and_then(|e| e.to_str());
    let same = extension.and_then(Format::parse) == Some(format);
    let suffix = match (same, export.format.is_none() && edit.is_identity()) {
        (false, _) => "",
        (true, true) => "-min",
        (true, false) => "-edited",
    };
    let mut name = source
        .file_stem()
        .ok_or("invalid image path")?
        .to_os_string();
    name.push(format!("{suffix}{number}."));
    name.push(extension.filter(|_| same).unwrap_or(format.extension()));
    Ok(source.with_file_name(name))
}

fn pictures() -> Option<PathBuf> {
    let folder = std::env::var_os("XDG_PICTURES_DIR").map(PathBuf::from);
    if let Some(folder) = folder.filter(|f| f.is_dir()) {
        return Some(folder);
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let pictures = home.join("Pictures");
    Some(if pictures.is_dir() { pictures } else { home })
}

/// The local time as `YYYYMMDD-HHMMSS`.
fn timestamp() -> String {
    // localtime_r only writes the zeroed struct it is given.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Shortens the home folder to `~`.
fn shown(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// PNG bytes for the clipboard, delivered to paste requests once encoded.
#[derive(Default)]
pub(super) struct Clip(Mutex<Option<Option<Arc<Vec<u8>>>>>, Condvar);
impl Clip {
    fn set(&self, bytes: Option<Arc<Vec<u8>>>) {
        *self.0.lock().unwrap() = Some(bytes);
        self.1.notify_all();
    }
    /// Waits for encoding to finish, returning `None` when it failed.
    pub(super) fn wait(&self) -> Option<Arc<Vec<u8>>> {
        let mut bytes = self.0.lock().unwrap();
        while bytes.is_none() {
            bytes = self.1.wait(bytes).unwrap();
        }
        bytes.clone().flatten()
    }
}
/// Releases paste requests without data when encoding ends without a result,
/// such as after a panic or when the task never runs.
struct ClipGuard(Arc<Clip>);
impl Drop for ClipGuard {
    fn drop(&mut self) {
        if self.0.0.lock().unwrap().is_none() {
            self.0.set(None);
        }
    }
}
enum Snapshot {
    Edited(Arc<Doc>, EditState),
    Source(Arc<Source>),
}
fn clipboard_png(snapshot: Snapshot) -> crate::Result<Vec<u8>> {
    let mut raster = match snapshot {
        Snapshot::Edited(doc, edit) => edit.apply(&*doc.raster(&edit)?)?,
        Snapshot::Source(source) => Raster::load(&source.read()?, source.path())?,
    };
    // Paste targets often ignore profiles, so the clipboard holds plain sRGB without
    // private metadata, even for PNG sources.
    raster.convert_srgb()?;
    (raster.exif, raster.xmp) = (None, None);
    encode::fast_png(&raster)
}

impl App {
    pub(super) fn editing(&self, id: u64) -> bool {
        self.pins.get(&id).is_some_and(Pin::editing)
    }
    /// Enters or leaves edit mode.
    pub(super) fn toggle_edit(&mut self, id: u64) {
        let serial = self.id();
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        if pin.work == Work::Loading || pin.request.is_some() {
            return;
        }
        let restore = (pin.zoom, pin.size, pin.inspect, pin.center);
        match pin.editor.as_deref_mut() {
            Some(editor) if editor.active => return pin.exit_edit(),
            Some(editor) => (editor.active, editor.restore) = (true, restore),
            None => {
                pin.editor = Some(Box::new(Editor {
                    serial,
                    doc: Arc::new(Doc {
                        source: pin.source.clone(),
                        cell: OnceLock::new(),
                        masks: Mutex::default(),
                    }),
                    size: pin.source.size,
                    history: History::default(),
                    active: true,
                    tool: Tool::Adjust,
                    back: Tool::Adjust,
                    tone: 0,
                    aspect: Aspect::Free,
                    lock: false,
                    clicked: None,
                    crop: [0.0; 4],
                    drag: None,
                    hover: None,
                    hover_since: Instant::now(),
                    tip: false,
                    pressed: None,
                    crop_hover: None,
                    comparing: false,
                    menu: false,
                    armed: None,
                    saved: None,
                    stepping: None,
                    refit: None,
                    turning: None,
                    settle: None,
                    slide: None,
                    export: Export::default(),
                    estimate: None,
                    estimating: false,
                    previewing: false,
                    requested: None,
                    based: None,
                    cache: Arc::default(),
                    restore,
                    confirm: false,
                    cutting: None,
                    seen: REMOVING,
                }));
                pin.playing = false;
                // A render still running would replace the base meant for previews.
                pin.invalidate();
            }
        }
        // The window keeps its place and only shrinks when the dock would leave the screen.
        let room = pin.bounds.1 - hud::GAP - hud::CARD_H;
        if pin.size.1 > room && room > 0 {
            let content = pin.content();
            pin.zoom = fit_in(content, (pin.size.0, room), 1.0);
            pin.size_to_zoom();
            pin.resized();
        }
        (pin.inspect, pin.motion) = (false, None);
        pin.dirty();
    }
    /// Handles a key in edit mode, returning whether it was an editing key.
    pub(super) fn edit_key(&mut self, id: u64, key: u32, shift: bool) -> bool {
        let Some(pin) = self.pins.get_mut(&id) else {
            return false;
        };
        let Some(editor) = pin.editor.as_deref() else {
            return false;
        };
        let (tool, confirm) = (editor.tool, editor.confirm && editor.tool == Tool::Cutout);
        let arrow = match key {
            keysyms::KEY_Left => Some((-1, 0)),
            keysyms::KEY_Right => Some((1, 0)),
            keysyms::KEY_Up => Some((0, -1)),
            keysyms::KEY_Down => Some((0, 1)),
            _ => None,
        };
        if let Some((dx, dy)) = arrow {
            let frame = editor.image_size();
            let [x0, y0, x1, y1] = editor.crop;
            let cropped = x1 - x0 < frame.0 || y1 - y0 < frame.1;
            let slider = editor.tab_slider();
            let tone = editor.tone;
            let editor = pin.editor.as_deref_mut().unwrap();
            match (tool, slider) {
                // With a box to move, arrows nudge it, and otherwise they straighten.
                (Tool::Crop, _) if cropped && editor.drag.is_none() => {
                    let step = if shift { 10 } else { 1 };
                    pin.nudge((dx * step, dy * step));
                }
                (Tool::Adjust, _) if dy != 0 => {
                    editor.tone = (tone as i32 + dy).rem_euclid(3) as usize;
                    pin.dirty();
                }
                (_, Some(slider)) if dx != 0 => pin.step_slider(slider, dx, shift),
                _ => {}
            }
            return true;
        }
        let control = match key {
            keysyms::KEY_c | keysyms::KEY_z => Control::Tab(Tool::Crop),
            keysyms::KEY_s => Control::Tab(Tool::Resize),
            keysyms::KEY_t => Control::Tab(Tool::Adjust),
            keysyms::KEY_x => Control::Tab(Tool::Export),
            keysyms::KEY_b if tool == Tool::Cutout => Control::Cutout,
            keysyms::KEY_b => Control::Tab(Tool::Cutout),
            keysyms::KEY_r => Control::Turn(!shift),
            keysyms::KEY_h => Control::FlipH,
            keysyms::KEY_v => Control::FlipV,
            keysyms::KEY_space => {
                self.compare(id, true);
                return true;
            }
            keysyms::KEY_Return | keysyms::KEY_KP_Enter if confirm => Control::Download,
            keysyms::KEY_Return | keysyms::KEY_KP_Enter if tool == Tool::Crop => {
                Control::Tab(Tool::Crop)
            }
            keysyms::KEY_Escape => {
                self.edit_back(id);
                return true;
            }
            _ => return false,
        };
        self.control(id, control);
        true
    }
    /// Handles a key release in edit mode.
    pub(super) fn edit_key_release(&mut self, id: u64, key: u32) {
        if key == keysyms::KEY_space {
            self.compare(id, false);
        }
    }
    /// Shows the unedited image while `on`.
    pub(super) fn compare(&mut self, id: u64, on: bool) {
        if let Some(pin) = self.pins.get_mut(&id)
            && let Some(editor) = pin.editor.as_deref_mut().filter(|e| e.comparing != on)
        {
            editor.comparing = on;
            pin.dirty();
        }
    }
    pub(super) fn control(&mut self, id: u64, control: Control) {
        match control {
            Control::Save => self.save(id, false),
            Control::Overwrite => {
                let Some(editor) = self.pins.get_mut(&id).and_then(|p| p.editor.as_deref_mut())
                else {
                    return;
                };
                // The first click arms overwriting and the second writes.
                if editor.armed.take().is_some() {
                    self.save(id, true);
                } else {
                    editor.armed = Some(Instant::now() + Duration::from_secs(3));
                }
                if let Some(pin) = self.pins.get_mut(&id) {
                    pin.dirty();
                }
            }
            Control::Cutout => self.cutout(id, false),
            Control::Download => self.cutout(id, true),
            _ => {
                if let Some(pin) = self.pins.get_mut(&id) {
                    pin.control(control);
                }
            }
        }
    }
    pub(super) fn undo(&mut self, id: u64, redo: bool) {
        if let Some(pin) = self.pins.get_mut(&id).filter(|p| p.editing()) {
            pin.history(if redo { History::redo } else { History::undo });
        }
    }
    fn widgets(&mut self, id: u64) -> Option<Vec<hud::Widget>> {
        let pin = self.pins.get(&id)?;
        let editor = pin.editor.as_deref().filter(|e| e.active)?;
        let (x, y, width) = pin.card();
        let scale = pin.scale as f32;
        let mut widgets = hud::layout(editor, &mut self.labels, scale, width as f32);
        // Pointer positions on the dock are relative to the image.
        for widget in &mut widgets {
            widget.rect.0 += x as f32;
            widget.rect.1 += y as f32;
        }
        Some(widgets)
    }
    /// Handles a left press in edit mode, returning whether the dock or image took it.
    pub(super) fn edit_press(&mut self, id: u64, position: (f64, f64), shift: bool) -> bool {
        let Some(widgets) = self.widgets(id) else {
            return false;
        };
        let point = (position.0 as f32, position.1 as f32);
        let hit = hud::hit(&widgets, point);
        let pin = self.pins.get_mut(&id).unwrap();
        let editor = pin.editor.as_deref_mut().unwrap();
        // Clicking anywhere else closes the format picker, and other controls still take the click.
        if editor.menu
            && !matches!(
                hit,
                hud::Hit::Control(Control::Format(_) | Control::Menu, _)
            )
        {
            editor.menu = false;
            pin.dirty();
            if !matches!(hit, hud::Hit::Control(..)) {
                return true;
            }
        }
        let editor = pin.editor.as_deref_mut().unwrap();
        match hit {
            hud::Hit::Control(Control::Slider(slider), rect) => {
                let now = Instant::now();
                let last = editor.clicked.replace((slider, now));
                if last.is_some_and(|(s, at)| s == slider && now - at < Duration::from_millis(400))
                {
                    editor.clicked = None;
                    let state = editor.with_value(slider, slider.origin());
                    pin.change(|s, _| *s = state);
                } else {
                    editor.drag = Some(Drag::Slider {
                        slider,
                        rect,
                        origin: point.0,
                        from: editor.value(slider),
                        fine: shift,
                        moved: false,
                        pending: true,
                        quality: editor.export.quality,
                    });
                    pin.dirty();
                }
            }
            hud::Hit::Control(control, _) => {
                editor.pressed = Some(control);
                pin.dock_redraw = true;
                if control == Control::Compare {
                    self.compare(id, true);
                }
            }
            // Disabled controls swallow the click, and empty dock space moves the window like the
            // image does.
            hud::Hit::Disabled(_) => {}
            hud::Hit::Panel => return false,
            hud::Hit::None => return pin.grab(position),
        }
        true
    }
    pub(super) fn edit_motion(
        &mut self,
        id: u64,
        position: (f64, f64),
        (shift, alt): (bool, bool),
    ) {
        let Some(widgets) = self.widgets(id) else {
            return;
        };
        let point = (position.0 as f32, position.1 as f32);
        let pin = self.pins.get_mut(&id).unwrap();
        let (stage, crop) = (pin.stage(), pin.crop_rect());
        let editor = pin.editor.as_deref_mut().unwrap();
        let hit = hud::hit(&widgets, point);
        let hover = match hit {
            hud::Hit::Control(control, _) | hud::Hit::Disabled(control) => Some(control),
            _ => None,
        };
        if editor.hover != hover {
            (editor.hover, editor.hover_since, editor.tip) = (hover, Instant::now(), false);
            pin.dock_redraw = true;
        }
        let editor = pin.editor.as_deref_mut().unwrap();
        let handle = crop
            .filter(|_| editor.drag.is_none() && matches!(hit, hud::Hit::None))
            .and_then(|rect| hud::crop_handle(rect, point))
            .filter(|&h| h != (0, 0));
        if editor.crop_hover != handle {
            editor.crop_hover = handle;
            pin.redraw = true;
        }
        let editor = pin.editor.as_deref_mut().unwrap();
        match editor.drag {
            Some(Drag::Slider { .. }) => pin.slide(point.0, shift),
            Some(Drag::Crop {
                handle,
                from,
                start,
                min,
            }) => {
                if let Some(stage) = stage {
                    let ratio = editor.ratio().or_else(|| {
                        let [x0, y0, x1, y1] = start;
                        // Shift keeps the shape of the box at the press.
                        (shift && handle.is_some()).then(|| (x1 - x0) / (y1 - y0))
                    });
                    let to = stage.point(position);
                    let frame = stage.frame;
                    editor.crop = drag_crop(handle, from, start, to, frame, min, ratio, alt);
                    pin.redraw = true;
                }
            }
            Some(Drag::Scale { .. }) => pin.stretch(position),
            None => {}
        }
    }
    pub(super) fn edit_release(&mut self, id: u64, position: (f64, f64)) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        let Some(editor) = pin.editor.as_deref_mut() else {
            return;
        };
        match editor.drag.take() {
            Some(Drag::Slider {
                slider,
                rect,
                moved: false,
                pending,
                ..
            }) => pin.jump(slider, rect, position.0 as f32, pending),
            // Each crop gesture is one undoable edit.
            Some(Drag::Crop { .. }) => {
                editor.commit_crop();
                editor.stepping = None;
            }
            Some(Drag::Scale {
                shown: [l, t, r, b],
                ..
            }) => {
                let from = (l as f32, t as f32, (r - l) as f32, (b - t) as f32);
                editor.settle = Some((Anim::now(160), from));
            }
            _ => {}
        }
        let editor = pin.editor.as_deref_mut().unwrap();
        let (pressed, hover) = (editor.pressed.take(), editor.hover);
        pin.dirty();
        match pressed {
            Some(Control::Compare) => self.compare(id, false),
            // Buttons act on release over them, so sliding off cancels.
            Some(control) if hover == Some(control) => self.control(id, control),
            _ => {}
        }
    }
    /// Steps the slider under `position` by wheel `steps`, or cycles formats over the picker.
    pub(super) fn edit_scroll(&mut self, id: u64, position: (f64, f64), steps: i32, shift: bool) {
        let Some(widgets) = self.widgets(id) else {
            return;
        };
        let point = (position.0 as f32, position.1 as f32);
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        match hud::hit(&widgets, point) {
            hud::Hit::Control(Control::Slider(slider), _) => pin.step_slider(slider, -steps, shift),
            hud::Hit::Control(Control::Menu | Control::Format(_), _) => {
                let editor = pin.editor.as_deref_mut().unwrap();
                let index = FORMATS.iter().position(|(f, _)| *f == editor.export.format);
                let next = (index.unwrap_or(0) as i32 + steps).rem_euclid(FORMATS.len() as i32);
                (editor.export.format, editor.armed) = (FORMATS[next as usize].0, None);
                pin.dirty();
            }
            _ => {}
        }
    }
    pub(super) fn edit_leave(&mut self, id: u64) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        if let Some(editor) = pin.editor.as_deref_mut()
            && (editor.hover.is_some() || editor.crop_hover.is_some())
        {
            (editor.hover, editor.crop_hover, editor.tip) = (None, None, false);
            pin.dirty();
        }
    }
    /// The pointer shape at `position` in edit mode.
    pub(super) fn edit_cursor(&mut self, id: u64, position: (f64, f64)) -> Shape {
        let Some(widgets) = self.widgets(id) else {
            return Shape::Default;
        };
        let pin = &self.pins[&id];
        let point = (position.0 as f32, position.1 as f32);
        let (handle, held) = match pin.editor.as_deref().and_then(|e| e.drag) {
            Some(Drag::Slider { .. }) => return Shape::EwResize,
            Some(Drag::Crop { handle: None, .. }) => return Shape::Crosshair,
            Some(Drag::Crop { handle, .. }) => (handle, true),
            Some(Drag::Scale { handle, .. }) => (Some(handle), true),
            None => match hud::hit(&widgets, point) {
                hud::Hit::Control(Control::Slider(_), _) => return Shape::EwResize,
                hud::Hit::Control(..) => return Shape::Pointer,
                hud::Hit::Panel | hud::Hit::Disabled(_) => return Shape::Default,
                hud::Hit::None => match (pin.scale_rect(), pin.crop_rect()) {
                    (Some(rect), _) => (
                        hud::crop_handle(rect, point).filter(|&h| h != (0, 0)),
                        false,
                    ),
                    (_, Some(crop)) => (hud::crop_handle(crop, point), false),
                    _ => return Shape::Default,
                },
            },
        };
        match handle {
            Some((0, 0)) if held => Shape::Grabbing,
            Some((0, 0)) => Shape::Grab,
            Some((-1, -1) | (1, 1)) => Shape::NwseResize,
            Some((-1, 1) | (1, -1)) => Shape::NeswResize,
            Some((_, 0)) => Shape::EwResize,
            Some(_) => Shape::NsResize,
            None if pin.stage().is_some_and(|s| hud::contains(s.whole(), point)) => {
                Shape::Crosshair
            }
            None => Shape::Default,
        }
    }
    /// Cancels a drag, closes the format picker or download prompt, or leaves edit mode.
    pub(super) fn edit_back(&mut self, id: u64) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        if pin.cancel_drag() {
            return;
        }
        let Some(editor) = pin.editor.as_deref_mut() else {
            return;
        };
        if editor.menu || editor.confirm || editor.armed.is_some() {
            (editor.menu, editor.confirm, editor.armed) = (false, false, None);
            pin.dirty();
        } else {
            pin.exit_edit();
        }
    }
    fn previewed(
        &mut self,
        id: u64,
        serial: u64,
        edit: EditState,
        result: Result<Arc<Frame>, String>,
        qh: &QueueHandle<App>,
    ) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        let Some(editor) = pin.editor.as_deref_mut().filter(|e| e.serial == serial) else {
            return;
        };
        editor.previewing = false;
        match result {
            Ok(frame) => {
                editor.based = Some(edit);
                pin.shown = None;
                self.present(id, frame, None, false, qh);
            }
            // The edits stay so the change that failed can be undone.
            Err(error) => self.toast(id, error),
        }
    }
    pub(super) fn toast(&mut self, id: u64, text: String) {
        if let Some(pin) = self.pins.get_mut(&id) {
            pin.toast = Some((text, Instant::now() + Duration::from_secs(3)));
            pin.dirty();
        }
    }
    /// Saves next to the source, or replaces it when `overwrite` is set.
    pub(super) fn save(&mut self, id: u64, overwrite: bool) {
        let Some(editor) = self.pins.get(&id).and_then(|p| p.editor.as_deref()) else {
            return;
        };
        if overwrite && editor.can_overwrite() != Some(true) {
            return;
        }
        let (doc, key, serial) = (editor.doc.clone(), editor.key(), editor.serial);
        // The estimate of the same export is the file to write.
        let encoded = (editor.estimate.as_ref())
            .filter(|(k, _)| *k == key)
            .and_then(|(_, r)| r.as_ref().ok())
            .map(|e| e.after.clone());
        let spawned = self.worker.as_ref().unwrap().spawn(move || {
            let result = save(&doc, key, encoded, overwrite).map_err(|e| e.to_string());
            Box::new(move |app: &mut App, _: &QueueHandle<App>| {
                // Reload a replaced source only when no edits were made since saving.
                let reload = overwrite
                    && matches!(result, Ok(Some(_)))
                    && (app.pins.get(&id).and_then(|p| p.editor.as_deref()))
                        .is_some_and(|e| e.serial == serial && e.history.current == key.0);
                if matches!(result, Ok(Some(_)))
                    && let Some(pin) = app.pins.get_mut(&id)
                    && let Some(editor) = (pin.editor.as_deref_mut()).filter(|e| e.serial == serial)
                {
                    editor.saved = Some(key.0);
                    pin.dirty();
                }
                let text = match result {
                    Ok(None) => "Already optimal".into(),
                    Ok(Some(saved)) => {
                        let mut path = shown(&saved.path);
                        if path.chars().count() > 48 {
                            path = saved.path.file_name().unwrap().to_string_lossy().into();
                        }
                        format!(
                            "Saved {path} {} → {}",
                            size(saved.before),
                            size(saved.after)
                        )
                    }
                    Err(error) => error,
                };
                app.toast(id, text);
                if reload {
                    app.reload(id);
                }
            })
        });
        if !spawned {
            self.toast(id, "cannot start saving".into());
        }
    }
    /// Removes the background of the cropped area or toggles a removed one. A model that is
    /// not downloaded yet waits for `confirmed`.
    fn cutout(&mut self, id: u64, confirmed: bool) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        pin.set_tab(Tool::Cutout);
        let Some(editor) = pin.editor.as_deref_mut().filter(|e| e.cutting.is_none()) else {
            return;
        };
        editor.confirm = false;
        pin.dirty();
        let editor = pin.editor.as_deref_mut().unwrap();
        if editor.history.current.cutout.is_some() {
            return pin.change(|s, _| s.cutout = None);
        }
        let region = editor.history.current.region(editor.size);
        if editor.doc.mask(region).is_some() {
            return pin.change(|s, _| s.cutout = Some(region));
        }
        let cached = if confirmed {
            None
        } else {
            match cutout::cached_model() {
                Ok(Some(path)) => Some(path),
                Ok(None) => {
                    editor.confirm = true;
                    return;
                }
                Err(error) => return self.toast(id, error.to_string()),
            }
        };
        let (doc, serial) = (editor.doc.clone(), editor.serial);
        let progress = Arc::new(AtomicU32::new(REMOVING));
        editor.cutting = Some(progress.clone());
        let token = progress.clone();
        let spawned = self.worker.as_ref().unwrap().spawn(move || {
            let result = (|| -> crate::Result<()> {
                doc.get()?;
                let model = match cached {
                    Some(path) => path,
                    None => cutout::default_model(&mut |done, total| {
                        let percent = (done * 100 / total.max(1)).min(99) as u32;
                        progress.store(percent, Ordering::Relaxed);
                    })?,
                };
                progress.store(REMOVING, Ordering::Relaxed);
                let mask = cut(&doc, region, &model)?;
                doc.masks.lock().unwrap().push((region, Arc::new(mask)));
                Ok(())
            })()
            .map_err(|e| e.to_string());
            Box::new(move |app: &mut App, _: &QueueHandle<App>| {
                app.cut(id, serial, &token, region, result)
            })
        });
        if !spawned {
            editor.cutting = None;
            self.toast(id, "cannot start removing the background".into());
        }
    }
    fn cut(
        &mut self,
        id: u64,
        serial: u64,
        token: &Arc<AtomicU32>,
        region: Rect,
        result: Result<(), String>,
    ) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        let Some(editor) = pin.editor.as_deref_mut().filter(|e| {
            e.serial == serial && e.cutting.as_ref().is_some_and(|p| Arc::ptr_eq(p, token))
        }) else {
            return;
        };
        editor.cutting = None;
        let active = editor.active;
        pin.toast = None;
        pin.dirty();
        match result {
            // A pin that left edit mode meanwhile keeps the result for the next toggle.
            Ok(()) if active => pin.change(|s, _| s.cutout = Some(region)),
            Ok(()) => {}
            Err(error) => self.toast(id, error),
        }
    }
    /// Copies the shown image as PNG to the clipboard of `seat`.
    pub(super) fn copy(&mut self, id: u64, seat: u32, qh: &QueueHandle<App>) {
        let (Some(pin), Some(seat)) = (self.pins.get(&id), self.seats.get(&seat)) else {
            return;
        };
        let (Some(manager), Some(device)) = (&self.data_manager, &seat.data_device) else {
            self.toast(id, "The clipboard is unavailable".into());
            return;
        };
        let snapshot = match pin.editor.as_deref() {
            Some(e) if !e.history.current.is_identity() => {
                Snapshot::Edited(e.doc.clone(), e.history.current)
            }
            _ => Snapshot::Source(pin.source.clone()),
        };
        let clip = Arc::new(Clip::default());
        let source = manager.create_data_source(qh, clip.clone());
        source.offer("image/png".into());
        device.set_selection(Some(&source), seat.serial);
        if let Some(old) = self.clipboard.replace(source) {
            old.destroy();
        }
        let encoded = ClipGuard(clip.clone());
        let spawned = self.worker.as_ref().unwrap().spawn(move || {
            let result = clipboard_png(snapshot).map(Arc::new);
            encoded.0.set(result.as_ref().ok().cloned());
            let result = result.map_err(|e| e.to_string());
            Box::new(move |app: &mut App, _: &QueueHandle<App>| {
                let text = result.map_or_else(|e| e, |_| "Copied to clipboard".into());
                app.toast(id, text);
            })
        });
        if !spawned {
            self.toast(id, "cannot start copying".into());
        }
    }
}
