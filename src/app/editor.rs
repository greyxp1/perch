//! Edit mode of a pin: tools, background previews, size estimates, saving and copying.
use super::{App, Pin, Work, hud, worker::Worker};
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
    Cutout,
    Export,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Control {
    Tab(Tool),
    /// A quarter turn, clockwise when set.
    Turn(bool),
    FlipH,
    FlipV,
    /// Selects the scale slider of the crop tab when set, or the rotation slider.
    Scaling(bool),
    Rotate,
    /// The output size slider of the crop tab.
    Scale,
    /// Selects the tone adjustment the slider changes.
    Param(usize),
    Tone,
    Cutout,
    Download,
    Cancel,
    Format(Option<Format>),
    Lossy(bool),
    Quality,
    Keep,
    Save,
    Overwrite,
    Reset,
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
#[derive(Clone, Copy)]
enum Drag {
    /// The slider with its track, and whether history still needs the pre-drag state.
    Slider(Control, hud::Rect, bool),
    /// The grabbed edges, or `None` for a new box, with the image point and box at the press
    /// and the smallest box size.
    Crop(Option<(i8, i8)>, (f64, f64), [f64; 4], (f64, f64)),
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

/// How the crop view shows the frame that crop boxes refer to, with the whole rotated image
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

type Cached = (EditState, (u32, u32), Raster);
pub(super) struct Editor {
    serial: u64,
    doc: Arc<Doc>,
    /// Size of the unedited image, which edit coordinates refer to.
    pub(super) size: (u32, u32),
    pub(super) history: History,
    pub(super) active: bool,
    pub(super) tool: Tool,
    /// The tab to return to after cropping.
    back: Tool,
    /// The tone adjustment the slider changes.
    pub(super) tone: usize,
    /// Whether the crop tab stretches the image rather than cropping and rotating it.
    pub(super) scaling: bool,
    /// The slider last pressed and when, to reset it on a double click.
    clicked: Option<(Control, Instant)>,
    /// Corners of the crop box in pixels of the rotated image while cropping.
    crop: [f64; 4],
    drag: Option<Drag>,
    pub(super) hover: Option<Control>,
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
    /// Logical width the dock needs.
    pub(super) min: i32,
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
/// The scale percent at slider `fraction`, from 10% through 100% at the center to 200%.
fn scale_percent(fraction: f32) -> f64 {
    let f = f64::from(fraction);
    match f {
        // The center catches the pointer so the original size is easy to return to.
        _ if (f - 0.5).abs() < 0.02 => 100.0,
        _ if f < 0.5 => 10.0 + f * 180.0,
        _ => f * 200.0,
    }
}
/// The rotation at slider `fraction`, from -180° through 0° at the center to 180°.
fn rotation(fraction: f32) -> i16 {
    let value = (fraction - 0.5) * 3600.0;
    // A catch narrower than a degree at each quarter turn keeps fine horizon adjustments
    // reachable.
    let quarter = (value / 900.0).round() * 900.0;
    if (value - quarter).abs() < 9.0 {
        quarter as i16
    } else {
        value.round() as i16
    }
}
/// The slider fraction showing scale `percent`.
pub(super) fn scale_fraction(percent: f64) -> f32 {
    let f = if percent < 100.0 {
        (percent - 10.0) / 180.0
    } else {
        percent / 200.0
    };
    f.clamp(0.0, 1.0) as f32
}
pub(super) fn tone(state: &mut EditState, index: usize) -> &mut i8 {
    match index {
        0 => &mut state.brightness,
        1 => &mut state.contrast,
        _ => &mut state.saturation,
    }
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
    /// The edits with the open crop box applied.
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
        self.drag = None;
        let (rect, size) = (self.crop_box(), self.size);
        self.history.change(|s| s.set_crop(size, Some(rect)));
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
                Err(error) if error.chars().count() > 28 => {
                    format!("{}…", error.chars().take(27).collect::<String>())
                }
                Err(error) => error.clone(),
            },
            _ => "…".into(),
        }
    }
    /// The output size as a percent of the cropped size, measured along its longer side.
    pub(super) fn percent(&self) -> f64 {
        let live = self.live();
        let ((cw, ch), (ow, oh)) = (live.cropped(self.size), live.output(self.size));
        let (from, to) = if cw >= ch { (cw, ow) } else { (ch, oh) };
        f64::from(to) * 100.0 / f64::from(from)
    }
    fn image_size(&self) -> (f64, f64) {
        let (w, h) = self.history.current.oriented(self.size);
        (f64::from(w), f64::from(h))
    }
}

impl Pin {
    pub(super) fn editing(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.active)
    }
    pub(super) fn cutting(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.cutting.is_some())
    }
    /// The dock below the image as its left edge, top and width in window coordinates.
    pub(super) fn dock_rect(&self) -> (i32, i32, i32) {
        let min = (self.editor.as_deref()).map_or(0, |e| e.min.min(self.bounds.0));
        let width = self.size.0.max(min);
        ((self.size.0 - width) / 2, self.size.1, width)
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
    /// Buffer pixels the content fills, centered in the window with an editor.
    fn content_px(&self) -> (i32, i32, i32, i32) {
        let buffer = self.buffer_size();
        if self.editor.is_none() {
            return (0, 0, buffer.0, buffer.1);
        }
        let content = self.content();
        self.centered(content, fit_in(content, buffer, 1.0))
    }
    /// The crop view, which shows the whole rotated image around the frame.
    pub(super) fn stage(&self) -> Option<Stage> {
        let editor = self
            .editor
            .as_deref()
            .filter(|e| e.cropping() && !e.scaling)?;
        let (state, size) = (editor.history.current, editor.size);
        let frame @ (fw, fh) = editor.image_size();
        let px = f64::from(self.scale);
        let (scale, offset) = if state.straighten() == 0 {
            // Quarter turns show the base pixel for pixel.
            let oriented = state.oriented(size);
            let (x, y, w, h) = self.centered(oriented, fit_in(oriented, self.buffer_size(), 1.0));
            (
                (f64::from(w) / fw / px, f64::from(h) / fh / px),
                (f64::from(x) / px, f64::from(y) / px),
            )
        } else {
            let m = state.frame_map(size);
            let (sw, sh) = (f64::from(size.0), f64::from(size.1));
            let (x0, y0, x1, y1) = [(0.0, 0.0), (sw, 0.0), (0.0, sh), (sw, sh)]
                .into_iter()
                .map(|(x, y)| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]))
                .fold(
                    (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
                    |(x0, y0, x1, y1), (x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                );
            let (ww, wh) = (f64::from(self.size.0), f64::from(self.size.1));
            let s = (ww / (x1 - x0)).min(wh / (y1 - y0));
            (
                (s, s),
                ((ww - s * (x0 + x1)) / 2.0, (wh - s * (y0 + y1)) / 2.0),
            )
        };
        Some(Stage {
            scale,
            offset,
            frame,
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
        if editor.cropping() && editor.scaling {
            let cropped = state.cropped(size);
            return (
                EditState {
                    resize: None,
                    ..state
                },
                fitted(cropped, fit_in(cropped, buffer, 1.0)),
            );
        }
        if !editor.cropping() {
            let (_, _, w, h) = self.content_px();
            return (state, (w as u32, h as u32));
        }
        // The crop view rotates the source while composing, which keeps dragging the rotation
        // free of renders.
        let source = EditState {
            cutout: state.cutout,
            brightness: state.brightness,
            contrast: state.contrast,
            saturation: state.saturation,
            ..EditState::default()
        };
        let oriented = state.oriented(size);
        let fit = if state.straighten() != 0 {
            let turned = (size.1, size.0);
            fit_in(size, buffer, 1.0).max(fit_in(turned, buffer, 1.0))
        } else if oriented == size {
            fit_in(size, buffer, 1.0)
        } else {
            // Sides of the quarter turned image round the same way as in the stage.
            let (w, h) = fitted(oriented, fit_in(oriented, buffer, 1.0));
            return (source, (h, w));
        };
        (source, fitted(size, fit))
    }
    /// Buffer pixels the image fills while the crop tab stretches it.
    fn scale_px(&self) -> Option<(i32, i32, i32, i32)> {
        let editor = self
            .editor
            .as_deref()
            .filter(|e| e.cropping() && e.scaling)?;
        if let Some(Drag::Scale { shown, .. }) = editor.drag {
            let [l, t, r, b] = shown.map(|v| (v * f64::from(self.scale)).round() as i32);
            return Some((l, t, (r - l).max(1), (b - t).max(1)));
        }
        let state = editor.history.current;
        let (cropped, output) = (state.cropped(editor.size), state.output(editor.size));
        let buffer = self.buffer_size();
        // Shrinking shows against the unscaled size, while growing keeps the image in view.
        let zoom = fit_in(cropped, buffer, 1.0).min(fit_in(output, buffer, 1.0));
        Some(self.centered(output, zoom))
    }
    /// The stretched image in window coordinates while the crop tab scales it.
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
        if let Some(stage) = self.stage() {
            if based.geometry() != target.geometry() {
                return None;
            }
            let m = editor.history.current.frame_map(editor.size);
            let (gx, gy) = (f64::from(editor.size.0) / w, f64::from(editor.size.1) / h);
            let px = f64::from(self.scale);
            let (sx, sy) = (stage.scale.0 * px, stage.scale.1 * px);
            return Some([
                sx * m[0] * gx,
                sy * m[1] * gx,
                sx * m[2] * gy,
                sy * m[3] * gy,
                sx * m[4] + stage.offset.0 * px,
                sy * m[5] + stage.offset.1 * px,
            ]);
        }
        // Flips show at once by mirroring the last preview.
        let (mh, mv) = mirror(based, target, editor.size)?;
        let (x, y, rw, rh) = self.scale_px().unwrap_or_else(|| self.content_px());
        let (x, y, rw, rh) = (f64::from(x), f64::from(y), f64::from(rw), f64::from(rh));
        let (a, e) = if mh { (-rw / w, x + rw) } else { (rw / w, x) };
        let (d, f) = if mv { (-rh / h, y + rh) } else { (rh / h, y) };
        Some([a, 0.0, 0.0, d, e, f])
    }
    /// The crop box in window coordinates while cropping.
    pub(super) fn crop_rect(&self) -> Option<hud::Rect> {
        Some(self.stage()?.rect(self.editor.as_deref()?.crop))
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
    /// Leaves edit mode, applying an open crop box and dropping the editor when nothing
    /// was edited.
    fn exit_edit(&mut self) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        if editor.cropping() {
            editor.commit_crop();
            editor.tool = editor.back;
        }
        (editor.active, editor.drag, editor.hover, editor.confirm) = (false, None, None, false);
        if editor.history.current.is_identity() {
            self.close_editor();
        } else {
            self.fit_window();
        }
        self.title();
    }
    /// Discards the editor and restores the view from before editing.
    pub(super) fn close_editor(&mut self) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        (self.zoom, self.size, self.inspect, self.center) = editor.restore;
        self.redraw = true;
        self.resized();
    }
    /// Switches tabs, applying the crop box when leaving the crop tab.
    fn set_tab(&mut self, next: Tool) {
        let Some(editor) = self.editor.as_deref_mut().filter(|e| e.tool != next) else {
            return;
        };
        if editor.cropping() {
            editor.commit_crop();
        } else {
            editor.back = editor.tool;
        }
        if next == Tool::Crop {
            editor.load_crop();
            editor.scaling = false;
        }
        editor.confirm = false;
        editor.tool = next;
        self.redraw = true;
    }
    /// Leaves the crop tab for the previous one, applying the box when `commit` is set.
    fn end_crop(&mut self, commit: bool) {
        let Some(editor) = self.editor.as_deref_mut().filter(|e| e.cropping()) else {
            return;
        };
        if !commit {
            editor.drag = None;
            editor.load_crop();
        }
        let back = editor.back;
        self.set_tab(back);
    }
    /// Applies one undoable edit together with an open crop box.
    fn change(&mut self, edit: impl FnOnce(&mut EditState, (u32, u32))) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        editor.drag = None;
        let (size, cropping, rect) = (editor.size, editor.cropping(), editor.crop_box());
        editor.history.change(|s| {
            if cropping {
                s.set_crop(size, Some(rect));
            }
            edit(s, size);
        });
        if cropping {
            editor.load_crop();
        }
        self.redraw = true;
    }
    fn history(&mut self, step: fn(&mut History) -> bool) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        editor.drag = None;
        step(&mut editor.history);
        if editor.cropping() {
            editor.load_crop();
        }
        self.redraw = true;
    }
    fn control(&mut self, control: Control) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        match control {
            Control::Tab(Tool::Crop) if editor.cropping() => self.end_crop(true),
            Control::Tab(tab) => self.set_tab(tab),
            Control::Turn(clockwise) => self.change(|s, size| s.turn(size, clockwise)),
            Control::FlipH => self.change(|s, size| s.flip(size, true)),
            Control::FlipV => self.change(|s, size| s.flip(size, false)),
            Control::Param(index) => editor.tone = index,
            // Stretching keeps the crop box, so it is recorded first.
            Control::Scaling(scaling) => {
                if scaling {
                    editor.commit_crop();
                }
                editor.scaling = scaling;
            }
            Control::Cancel => editor.confirm = false,
            Control::Reset => {
                (editor.cutting, editor.confirm) = (None, false);
                self.history(History::reset);
            }
            Control::Done => self.exit_edit(),
            Control::Format(format) => editor.export.format = format,
            Control::Lossy(lossy) => editor.export.lossy = lossy,
            Control::Keep => editor.export.keep = !editor.export.keep,
            Control::Tone
            | Control::Rotate
            | Control::Scale
            | Control::Quality
            | Control::Cutout
            | Control::Download
            | Control::Save
            | Control::Overwrite => {}
        }
        self.redraw = true;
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
            editor.drag = Some(Drag::Scale {
                handle,
                from: position,
                start,
                rect,
                per: (f64::from(w) / f64::from(ow), f64::from(h) / f64::from(oh)),
                pending: true,
                shown: rect,
            });
            self.redraw = true;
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
        editor.drag = Some(Drag::Crop(
            handle,
            stage.point(position),
            editor.crop,
            stage.min(),
        ));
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
        // Corners keep the aspect ratio of the press, clamping the shared scale factor.
        if hx != 0 && hy != 0 {
            let max = (f64::from(cropped.0 * 2) / f64::from(before.0))
                .min(f64::from(cropped.1 * 2) / f64::from(before.1));
            let factor = (w / sw).abs().max((h / sh).abs()).min(max);
            (w, h) = (factor * sw * w.signum(), factor * sh * h.signum());
        }
        // Each side reaches up to twice the cropped size, the slider maximum.
        let side = |shown: f64, per: f64, held: i8, before: u32, cropped: u32| {
            if held == 0 {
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
        // The image stays against the edges the pointer does not hold.
        let span = |low: f64, high: f64, held: i8, signed: f64, length: f64| match held {
            1 if signed < 0.0 => (low - length, low),
            1 => (low, low + length),
            -1 if signed < 0.0 => (high, high + length),
            -1 => (high - length, high),
            _ => (low, high),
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
        self.redraw = true;
    }
    /// Sets the dragged slider from the pointer.
    fn slide(&mut self, pointer: f32) {
        let Some(editor) = self.editor.as_deref_mut() else {
            return;
        };
        let Some(Drag::Slider(control, rect @ (x, _, w, _), pending)) = editor.drag else {
            return;
        };
        let fraction = ((pointer - x - 6.0) / (w - 12.0)).clamp(0.0, 1.0);
        if pending && control == Control::Rotate && editor.cropping() {
            editor.commit_crop();
            editor.drag = Some(Drag::Slider(control, rect, pending));
        }
        let current = editor.history.current;
        let state = match control {
            Control::Tone => {
                let mut state = current;
                *tone(&mut state, editor.tone) = (fraction * 200.0 - 100.0).round() as i8;
                state
            }
            Control::Rotate => {
                let mut state = current;
                state.set_rotate(editor.size, rotation(fraction));
                state
            }
            // The resize records the crop box it is relative to.
            Control::Scale => {
                let live = editor.live();
                let resize = percent_size(&live, editor.size, scale_percent(fraction));
                if resize == live.resize {
                    current
                } else {
                    EditState { resize, ..live }
                }
            }
            Control::Quality => {
                editor.export.quality = (1.0 + fraction * 99.0).round() as u8;
                current
            }
            _ => current,
        };
        if state != current {
            // A drag is one undo step, recorded once it changes something.
            if pending {
                editor.history.checkpoint();
                editor.drag = Some(Drag::Slider(control, rect, false));
            }
            editor.history.current = state;
            // Crossing a quarter turn swaps the frame, which carries the crop box along.
            if state.turns() != current.turns() && editor.cropping() {
                editor.load_crop();
            }
        }
        self.redraw = true;
    }
}

/// The span from `from` toward `to`, at least `min` long and inside `0..=size`.
fn span(from: f64, to: f64, min: f64, size: f64) -> (f64, f64) {
    let (a, b) = if to >= from {
        (from, to.max(from + min))
    } else {
        (to.min(from - min), from)
    };
    let shift = (-a).max(0.0) - (b - size).max(0.0);
    ((a + shift).max(0.0), (b + shift).min(size))
}

/// Moves the crop box corners `start` as the pointer goes from `from` to `to`, keeping
/// the box at least `min` in size.
fn drag_crop(
    handle: Option<(i8, i8)>,
    from: (f64, f64),
    start: [f64; 4],
    to: (f64, f64),
    (w, h): (f64, f64),
    min: (f64, f64),
) -> [f64; 4] {
    let [x0, y0, x1, y1] = start;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    match handle {
        // A click or a small slip keeps the previous box.
        None if dx.abs() < min.0 / 4.0 && dy.abs() < min.1 / 4.0 => start,
        None => {
            let (x0, x1) = span(from.0, to.0, min.0, w);
            let (y0, y1) = span(from.1, to.1, min.1, h);
            [x0, y0, x1, y1]
        }
        Some((0, 0)) => {
            let (dx, dy) = (dx.clamp(-x0, w - x1), dy.clamp(-y0, h - y1));
            [x0 + dx, y0 + dy, x1 + dx, y1 + dy]
        }
        Some((hx, hy)) => {
            // Edges stop short of the opposite one instead of crossing it.
            let mut rect = start;
            match hx {
                -1 => rect[0] = (x0 + dx).min(x1 - min.0).max(0.0),
                1 => rect[2] = (x1 + dx).max(x0 + min.0).min(w),
                _ => {}
            }
            match hy {
                -1 => rect[1] = (y0 + dy).min(y1 - min.1).max(0.0),
                1 => rect[3] = (y1 + dy).max(y0 + min.1).min(h),
                _ => {}
            }
            rect
        }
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
            pin.redraw |= changed;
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
                    pin.redraw = true;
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
        let min = hud::min_width(&mut self.labels, pin.scale as f32);
        match pin.editor.as_deref_mut() {
            Some(editor) if editor.active => return pin.exit_edit(),
            Some(editor) => (editor.active, editor.min) = (true, min),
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
                    scaling: false,
                    clicked: None,
                    crop: [0.0; 4],
                    drag: None,
                    hover: None,
                    export: Export::default(),
                    estimate: None,
                    estimating: false,
                    previewing: false,
                    requested: None,
                    based: None,
                    cache: Arc::default(),
                    restore: (pin.zoom, pin.size, pin.inspect, pin.center),
                    min,
                    confirm: false,
                    cutting: None,
                    seen: REMOVING,
                }));
                pin.playing = false;
                // A render still running would replace the base meant for previews.
                pin.invalidate();
            }
        }
        (pin.inspect, pin.motion, pin.redraw) = (false, None, true);
        pin.title();
    }
    /// Handles a key in edit mode, returning whether it was an editing key.
    pub(super) fn edit_key(&mut self, id: u64, key: u32, shift: bool) -> bool {
        let Some(pin) = self.pins.get(&id) else {
            return false;
        };
        let Some(editor) = pin.editor.as_deref() else {
            return false;
        };
        let (cropping, confirm) = (
            editor.cropping(),
            editor.confirm && editor.tool == Tool::Cutout && pin.toast.is_none(),
        );
        let control = match key {
            keysyms::KEY_c | keysyms::KEY_z => Control::Tab(Tool::Crop),
            keysyms::KEY_r => Control::Turn(!shift),
            keysyms::KEY_h => Control::FlipH,
            keysyms::KEY_v => Control::FlipV,
            keysyms::KEY_t => Control::Tab(Tool::Adjust),
            keysyms::KEY_x => Control::Tab(Tool::Export),
            keysyms::KEY_b => Control::Cutout,
            keysyms::KEY_Return | keysyms::KEY_KP_Enter if confirm => Control::Download,
            keysyms::KEY_Return | keysyms::KEY_KP_Enter if cropping => Control::Tab(Tool::Crop),
            keysyms::KEY_Escape => {
                self.edit_back(id);
                return true;
            }
            _ => return false,
        };
        self.control(id, control);
        true
    }
    pub(super) fn control(&mut self, id: u64, control: Control) {
        match control {
            Control::Save => self.save(id, false),
            Control::Overwrite => self.save(id, true),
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
        let toast = pin.toast.as_ref().map(|(text, _)| text.as_str());
        let (x, y, width) = pin.dock_rect();
        let scale = pin.scale as f32;
        let mut widgets = hud::layout(editor, toast, &mut self.labels, scale, width as f32);
        // Pointer positions on the dock are relative to the image.
        for widget in &mut widgets {
            widget.rect.0 += x as f32;
            widget.rect.1 += y as f32;
        }
        Some(widgets)
    }
    /// Handles a left press in edit mode, returning whether the dock or image took it.
    pub(super) fn edit_press(&mut self, id: u64, position: (f64, f64)) -> bool {
        let Some(widgets) = self.widgets(id) else {
            return false;
        };
        let point = (position.0 as f32, position.1 as f32);
        let hit = hud::hit(&widgets, point);
        let pin = self.pins.get_mut(&id).unwrap();
        match hit {
            hud::Hit::Control(
                control @ (Control::Tone | Control::Rotate | Control::Scale | Control::Quality),
                rect,
            ) => {
                let editor = pin.editor.as_deref_mut().unwrap();
                let now = Instant::now();
                let last = editor.clicked.replace((control, now));
                let double = control != Control::Quality
                    && last.is_some_and(|(c, last)| {
                        c == control && now - last < Duration::from_millis(400)
                    });
                if double {
                    editor.clicked = None;
                    let index = editor.tone;
                    match control {
                        Control::Tone => pin.change(|s, _| *tone(s, index) = 0),
                        Control::Rotate => pin.change(|s, size| s.set_rotate(size, 0)),
                        _ => pin.change(|s, _| s.resize = None),
                    }
                } else {
                    editor.drag = Some(Drag::Slider(control, rect, true));
                    pin.slide(point.0);
                }
            }
            hud::Hit::Control(control, _) => self.control(id, control),
            // Empty dock space moves the window like the image does.
            hud::Hit::Panel => return false,
            hud::Hit::None => return pin.grab(position),
        }
        true
    }
    pub(super) fn edit_motion(&mut self, id: u64, position: (f64, f64)) {
        let Some(widgets) = self.widgets(id) else {
            return;
        };
        let point = (position.0 as f32, position.1 as f32);
        let pin = self.pins.get_mut(&id).unwrap();
        let stage = pin.stage();
        let editor = pin.editor.as_deref_mut().unwrap();
        let hover = match hud::hit(&widgets, point) {
            hud::Hit::Control(control, _) => Some(control),
            _ => None,
        };
        if editor.hover != hover {
            editor.hover = hover;
            pin.redraw = true;
        }
        let editor = pin.editor.as_deref_mut().unwrap();
        match editor.drag {
            Some(Drag::Slider(..)) => pin.slide(point.0),
            Some(Drag::Crop(handle, from, start, min)) => {
                if let Some(stage) = stage {
                    let to = stage.point(position);
                    editor.crop = drag_crop(handle, from, start, to, stage.frame, min);
                    pin.redraw = true;
                }
            }
            Some(Drag::Scale { .. }) => pin.stretch(position),
            None => {}
        }
    }
    pub(super) fn edit_release(&mut self, id: u64) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        let Some(editor) = pin.editor.as_deref_mut() else {
            return;
        };
        editor.drag = None;
        pin.redraw = true;
    }
    pub(super) fn edit_leave(&mut self, id: u64) {
        if let Some(pin) = self.pins.get_mut(&id)
            && let Some(editor) = pin.editor.as_deref_mut()
            && editor.hover.take().is_some()
        {
            pin.redraw = true;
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
            Some(Drag::Slider(..)) => return Shape::EwResize,
            Some(Drag::Crop(None, ..)) => return Shape::Crosshair,
            Some(Drag::Crop(handle, ..)) => (handle, true),
            Some(Drag::Scale { handle, .. }) => (Some(handle), true),
            None => match hud::hit(&widgets, point) {
                hud::Hit::Control(
                    Control::Tone | Control::Rotate | Control::Scale | Control::Quality,
                    _,
                ) => return Shape::EwResize,
                hud::Hit::Control(..) => return Shape::Pointer,
                hud::Hit::Panel => return Shape::Default,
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
    /// Cancels the download prompt or cropping, or leaves edit mode.
    pub(super) fn edit_back(&mut self, id: u64) {
        let Some(pin) = self.pins.get_mut(&id) else {
            return;
        };
        match pin.editor.as_deref() {
            Some(e) if e.confirm => pin.control(Control::Cancel),
            Some(e) if e.cropping() => pin.end_crop(false),
            _ => pin.exit_edit(),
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
            pin.redraw = true;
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
        (editor.confirm, pin.redraw) = (false, true);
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
        (pin.toast, pin.redraw) = (None, true);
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
