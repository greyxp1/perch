//! Inspection: the compositor pans and zooms the attached buffer through the viewport, with
//! the eased, cursor-anchored zoom of Suncord's image viewer.
use super::Pin;
use crate::document::View;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const DURATION: Duration = Duration::from_millis(120);
/// The pixels an inspection buffer holds at most, which bounds whole-image buffers.
const PIXELS: f64 = 4096.0 * 4096.0;

/// A zoom animation toward the pin's zoom and center.
pub(super) struct Motion {
    from: (f64, (f64, f64)),
    start: Instant,
    /// Whether it zooms in, out or neither, as -1, 1 or 0 like the target's change.
    direction: f64,
}
impl Motion {
    fn progress(&self) -> f64 {
        self.start.elapsed().as_secs_f64() / DURATION.as_secs_f64()
    }
}

/// CSS `ease-out`, the cubic Bézier through (0, 0), (0.58, 1), at time fraction `t`.
fn ease(t: f64) -> f64 {
    // The curve's x rises monotonically, so bisection finds the parameter at `t`.
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..24 {
        let s: f64 = (low + high) / 2.0;
        if 1.74 * s * s * (1.0 - s) + s.powi(3) < t {
            low = s;
        } else {
            high = s;
        }
    }
    let s = (low + high) / 2.0;
    3.0 * s * s - 2.0 * s.powi(3)
}

/// Scrolling gathered over one pointer frame.
#[derive(Default)]
pub(super) struct Scroll {
    pub(super) value: f64,
    pub(super) steps: i32,
    pub(super) wheel: bool,
}

/// Recent wheel detents, which speed up zooming when they come quickly.
#[derive(Default)]
pub(super) struct Wheel(VecDeque<(Instant, f64)>);
impl Wheel {
    pub(super) fn reset(&mut self) {
        self.0.clear();
    }
    /// The zoom distance in pixels of `scroll`, with whole detents accelerated by their rate
    /// and smooth scrolling kept proportional.
    pub(super) fn delta(&mut self, scroll: &Scroll, now: Instant) -> f64 {
        let steps = match scroll.steps {
            0 if scroll.wheel => scroll.value / 15.0,
            0 => {
                self.reset();
                return scroll.value.clamp(-120.0, 120.0);
            }
            steps => f64::from(steps),
        };
        if (self.0.back()).is_some_and(|&(time, last)| {
            now - time > Duration::from_millis(100) || last.signum() != steps.signum()
        }) {
            self.reset();
        }
        let mut gain = 1.0;
        if self.0.len() == 3 {
            let distance = steps.abs() + self.0.iter().skip(1).map(|s| s.1.abs()).sum::<f64>();
            let interval = (now - self.0[0].0).as_secs_f64() / distance;
            if interval < 0.1 {
                gain = (11.5 / (1.0 + 12.0 * interval).powi(3)).clamp(1.0, 8.0);
            }
        }
        self.0.push_back((now, steps));
        if self.0.len() > 3 {
            self.0.pop_front();
        }
        // The rate gain is too abrupt when mapped directly to exponential zoom.
        120.0 * steps * f64::sqrt(gain)
    }
}

impl Pin {
    pub(super) fn half(&self) -> (f64, f64) {
        (
            f64::from(self.source.size.0) / 2.0,
            f64::from(self.source.size.1) / 2.0,
        )
    }
    /// The window offset of the image center from the window center.
    fn offset(&self, (zoom, center): (f64, (f64, f64))) -> (f64, f64) {
        let half = self.half();
        ((half.0 - center.0) * zoom, (half.1 - center.1) * zoom)
    }
    fn center_at(&self, zoom: f64, offset: (f64, f64)) -> (f64, f64) {
        let half = self.half();
        (half.0 - offset.0 / zoom, half.1 - offset.1 / zoom)
    }
    /// The zoom and center shown partway through a zoom animation.
    pub(super) fn visible(&self) -> (f64, (f64, f64)) {
        let target = (self.zoom, self.center);
        let Some(motion) = self.motion.as_ref().filter(|m| m.progress() < 1.0) else {
            return target;
        };
        // Like CSS transforms, the scale and the offset interpolate separately.
        let eased = ease(motion.progress());
        let lerp = |a: f64, b: f64| a + (b - a) * eased;
        let (from, to) = (self.offset(motion.from), self.offset(target));
        let zoom = lerp(motion.from.0, target.0);
        let offset = (lerp(from.0, to.0), lerp(from.1, to.1));
        (zoom, self.center_at(zoom, offset))
    }
    /// Drops a finished zoom animation.
    pub(super) fn settle(&mut self) {
        if self.motion.as_ref().is_some_and(|m| m.progress() >= 1.0) {
            self.motion = None;
        }
    }
    /// Stops the zoom animation where it is.
    pub(super) fn stop(&mut self) {
        if self.motion.is_some() {
            (self.zoom, self.center) = self.visible();
            self.motion = None;
        }
    }
    /// The smallest and largest inspection zoom: fitted, and eight times that or twice the
    /// original size.
    pub(super) fn zoom_range(&self) -> (f64, f64) {
        let fit = self.fit_in(self.size, 1.0);
        (fit, (8.0 * fit).max(2.0))
    }
    /// Whether inspection is zoomed in past the fit, leaving something to pan.
    pub(super) fn zoomed(&self) -> bool {
        self.inspect && self.zoom > self.zoom_range().0 * (1.0 + 1e-9)
    }
    /// Zooms by `factor` from the visible view, keeping the image under `pointer` in place
    /// when zooming in and easing back toward the centered fit when zooming out.
    pub(super) fn zoom_by(&mut self, factor: f64, pointer: (f64, f64)) {
        let from = self.visible();
        let direction = (factor - 1.0).signum();
        // A reversal starts from the visible zoom instead of pursuing an unfinished target.
        let reversed =
            (self.motion.as_ref()).is_some_and(|m| m.progress() < 1.0 && m.direction != direction);
        let target = if reversed { from.0 } else { self.zoom } * factor;
        let (min, max) = self.zoom_range();
        let next = target.clamp(min, max);
        let start = self.offset(from);
        let offset = if next < from.0 {
            let ratio = (next - min) / (from.0 - min);
            (start.0 * ratio, start.1 * ratio)
        } else {
            let ratio = next / from.0;
            let point = (
                pointer.0 - f64::from(self.size.0) / 2.0,
                pointer.1 - f64::from(self.size.1) / 2.0,
            );
            (
                point.0 - (point.0 - start.0) * ratio,
                point.1 - (point.1 - start.1) * ratio,
            )
        };
        self.zoom = next;
        self.center = self.center_at(next, offset);
        self.clamp_center();
        self.motion = (from != (self.zoom, self.center)).then(|| Motion {
            from,
            start: Instant::now(),
            direction,
        });
        self.redraw = true;
    }
    /// Moves the view with the pointer.
    pub(super) fn pan(&mut self, (dx, dy): (f64, f64)) {
        self.center.0 -= dx / self.zoom;
        self.center.1 -= dy / self.zoom;
        self.clamp_center();
        self.redraw = true;
    }
    /// The image area to render while inspecting: the whole image at the density the zoom
    /// needs or more when it fits in `PIXELS`, or else the area around the view.
    pub(super) fn inspect_view(&self) -> View {
        let (sw, sh) = (f64::from(self.source.size.0), f64::from(self.source.size.1));
        // Beyond the original size the compositor enlarges the buffer.
        let need = (self.zoom * f64::from(self.scale)).min(1.0);
        let full = (PIXELS / (sw * sh)).sqrt().min(1.0);
        let (density, (left, top, w, h)) = if full >= need {
            (full, (0.0, 0.0, sw, sh))
        } else {
            let side = PIXELS.sqrt() / need;
            let w = side.max(f64::from(self.size.0) / self.zoom).min(sw);
            let h = side.max(f64::from(self.size.1) / self.zoom).min(sh);
            let left = (self.center.0 - w / 2.0).clamp(0.0, sw - w);
            let top = (self.center.1 - h / 2.0).clamp(0.0, sh - h);
            (need, (left, top, w, h))
        };
        View {
            width: (w * density).round().max(1.0) as u32,
            height: (h * density).round().max(1.0) as u32,
            left,
            top,
            span_width: w,
            span_height: h,
        }
    }
    /// The visible image area as left, top, right and bottom, within the image.
    fn visible_area(&self) -> (f64, f64, f64, f64) {
        let (sw, sh) = (f64::from(self.source.size.0), f64::from(self.source.size.1));
        if !self.inspect {
            return (0.0, 0.0, sw, sh);
        }
        let (zoom, (cx, cy)) = self.visible();
        let (hw, hh) = (
            f64::from(self.size.0) / zoom / 2.0,
            f64::from(self.size.1) / zoom / 2.0,
        );
        (
            (cx - hw).max(0.0),
            (cy - hh).max(0.0),
            (cx + hw).min(sw),
            (cy + hh).min(sh),
        )
    }
    /// The part of the base buffer the window shows as x, y, width and height in buffer
    /// pixels, or `None` for all of it.
    pub(super) fn source_rect(&self) -> Option<[f64; 4]> {
        let (base, shown) = (self.base.as_ref()?, self.shown?);
        let (l, t, r, b) = self.visible_area();
        let (bw, bh) = (f64::from(base.width), f64::from(base.height));
        let rw = ((r - l) * bw / shown.span_width).clamp(1.0, bw);
        let rh = ((b - t) * bh / shown.span_height).clamp(1.0, bh);
        let rx = ((l - shown.left) * bw / shown.span_width).clamp(0.0, bw - rw);
        let ry = ((t - shown.top) * bh / shown.span_height).clamp(0.0, bh - rh);
        let rect = [rx, ry, rw, rh];
        // A rectangle that covers the whole buffer needs no viewport source crop.
        (rect != [0.0, 0.0, bw, bh]).then_some(rect)
    }
    /// Whether the base buffer covers the visible area at the density the zoom needs.
    pub(super) fn covered(&self) -> bool {
        let (Some(base), Some(shown)) = (&self.base, self.shown) else {
            return false;
        };
        let (l, t, r, b) = self.visible_area();
        let slack = 1e-6 * shown.span_width.max(shown.span_height);
        let density = f64::from(base.width) / shown.span_width;
        let need = (self.visible().0 * f64::from(self.scale)).min(1.0);
        l >= shown.left - slack
            && t >= shown.top - slack
            && r <= shown.left + shown.span_width + slack
            && b <= shown.top + shown.span_height + slack
            && density >= need * 0.99
    }
}
