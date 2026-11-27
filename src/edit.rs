//! Non-destructive edits, applied the same way to previews and exports.
use crate::{Result, encode::Raster};
use fast_image_resize::{
    PixelType::U8x4,
    ResizeOptions, Resizer,
    images::{Image, ImageRef},
};

/// A rectangle `(x, y, width, height)` in pixels of the rotated and flipped image.
pub type Rect = (u32, u32, u32, u32);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct EditState {
    /// The area of the unrotated source whose background is removed before every other
    /// edit, leaving everything outside it transparent.
    pub cutout: Option<Rect>,
    pub crop: Option<Rect>,
    /// Mirrors of the source, applied before the rotation.
    pub flip_h: bool,
    pub flip_v: bool,
    /// Clockwise rotation in tenths of a degree, from -1800 to 1800. Quarter turns stay
    /// lossless and the rest zooms so the rotated image still fills the frame.
    pub rotate: i16,
    /// Output size after cropping.
    pub resize: Option<(u32, u32)>,
    pub brightness: i8,
    pub contrast: i8,
    pub saturation: i8,
}
impl EditState {
    pub fn is_identity(&self) -> bool {
        *self == Self::default()
    }
    /// Clockwise quarter turns before the flips that match the nearest quarter turn after
    /// them. A single flip reverses the turn, while both together are a half turn.
    pub fn turns(&self) -> u8 {
        let quarter = quarter(self.rotate);
        let quarter = if self.flip_h != self.flip_v {
            -quarter
        } else {
            quarter
        };
        quarter.rem_euclid(4) as u8
    }
    /// The rotation beyond the nearest quarter turn, within ±45°.
    pub fn straighten(&self) -> i16 {
        self.rotate - 900 * quarter(self.rotate)
    }
    /// The size of `size` after rotating.
    pub fn oriented(&self, (w, h): (u32, u32)) -> (u32, u32) {
        if self.turns() % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }
    pub fn cropped(&self, size: (u32, u32)) -> (u32, u32) {
        self.crop.map_or(self.oriented(size), |c| (c.2, c.3))
    }
    pub fn output(&self, size: (u32, u32)) -> (u32, u32) {
        self.resize.unwrap_or(self.cropped(size))
    }
    /// The edits without tone adjustments.
    pub fn geometry(&self) -> Self {
        Self {
            brightness: 0,
            contrast: 0,
            saturation: 0,
            ..*self
        }
    }

    /// Rotates the result a quarter turn, wrapping within ±180°.
    pub fn turn(&mut self, size: (u32, u32), clockwise: bool) {
        let rotate = self.rotate + if clockwise { 900 } else { -900 };
        let rotate = match rotate {
            1801.. => rotate - 3600,
            ..-1800 => rotate + 3600,
            _ => rotate,
        };
        self.set_rotate(size, rotate);
    }

    /// Sets the rotation, carrying the crop and resize along each quarter turn of the frame.
    pub fn set_rotate(&mut self, size: (u32, u32), rotate: i16) {
        let (mut w, mut h) = self.oriented(size);
        for _ in 0..(quarter(rotate) - quarter(self.rotate)).rem_euclid(4) {
            self.crop = self.crop.map(|(x, y, cw, ch)| (h - y - ch, x, ch, cw));
            self.resize = self.resize.map(|(w, h)| (h, w));
            (w, h) = (h, w);
        }
        self.rotate = rotate;
    }

    /// Mirrors the result, carrying the crop along.
    pub fn flip(&mut self, size: (u32, u32), horizontal: bool) {
        let (w, h) = self.oriented(size);
        self.crop = self.crop.map(|(x, y, cw, ch)| {
            if horizontal {
                (w - x - cw, y, cw, ch)
            } else {
                (x, h - y - ch, cw, ch)
            }
        });
        // A mirrored rotation turns the other way.
        let old = quarter(self.rotate);
        self.rotate = -self.rotate;
        // At exact 45° ties, negating can cross a quarter boundary; keep crop/resize in frame.
        let (mut w, mut h) = (w, h);
        for _ in 0..(quarter(self.rotate) - (-old)).rem_euclid(4) {
            self.crop = self.crop.map(|(x, y, cw, ch)| (h - y - ch, x, ch, cw));
            self.resize = self.resize.map(|(rw, rh)| (rh, rw));
            (w, h) = (h, w);
        }
        if horizontal {
            self.flip_h = !self.flip_h;
        } else {
            self.flip_v = !self.flip_v;
        }
        // Both flips are a half turn of the same frame, which keeps identical results equal.
        if self.flip_h && self.flip_v {
            (self.flip_h, self.flip_v) = (false, false);
            self.rotate += if self.rotate > 0 { -1800 } else { 1800 };
        }
    }

    /// Sets the crop, scaling any resize by the same factor as before.
    pub fn set_crop(&mut self, size: (u32, u32), crop: Option<Rect>) {
        let frame = self.oriented(size);
        let crop = crop.filter(|c| *c != (0, 0, frame.0, frame.1));
        let old = self.cropped(size);
        self.crop = crop;
        let new = self.cropped(size);
        self.resize = self.resize.map(|(w, h)| {
            let side = |n: u32, from: u32, to: u32| {
                ((f64::from(n) * f64::from(to) / f64::from(from)).round() as u32).max(1)
            };
            (side(w, old.0, new.0), side(h, old.1, new.1))
        });
    }

    /// Applies every edit at full resolution.
    pub fn apply(&self, raster: &Raster) -> Result<Raster> {
        let mut out = self.render(raster, self.resize)?;
        self.tone(&mut out);
        Ok(out)
    }

    /// Rotates, flips, crops and resizes to `size`, or the cropped size, without tone.
    pub fn render(&self, raster: &Raster, size: Option<(u32, u32)>) -> Result<Raster> {
        let source = (raster.width, raster.height);
        let frame = self.oriented(source);
        let (x, y, w, h) = self.crop.unwrap_or((0, 0, frame.0, frame.1));
        if x.checked_add(w).is_none_or(|r| r > frame.0)
            || y.checked_add(h).is_none_or(|b| b > frame.1)
            || w == 0
            || h == 0
        {
            return Err("the crop is outside the image".into());
        }
        if self.straighten() != 0 {
            return self.render_straightened(raster, (x, y, w, h), size);
        }
        // Resizing commutes with rotating and flipping, so the crop resizes in
        // source orientation and only the smaller result is reoriented.
        let (sx, sy, sw, sh) = self.unorient((x, y, w, h), source);
        let (tw, th) = self.oriented(size.unwrap_or((w, h)));
        let rgba = if (sw, sh) == (tw, th) {
            let mut rgba = Vec::with_capacity(sw as usize * sh as usize * 4);
            for row in sy..sy + sh {
                let start = (row as usize * source.0 as usize + sx as usize) * 4;
                rgba.extend_from_slice(&raster.rgba[start..start + sw as usize * 4]);
            }
            rgba
        } else {
            let mut target = Image::new(tw.max(1), th.max(1), U8x4);
            Resizer::new().resize(
                &ImageRef::new(source.0, source.1, &raster.rgba, U8x4)?,
                &mut target,
                &ResizeOptions::new().crop(
                    f64::from(sx),
                    f64::from(sy),
                    f64::from(sw),
                    f64::from(sh),
                ),
            )?;
            target.into_vec()
        };
        let (width, height, rgba) = self.orient(tw.max(1), th.max(1), &rgba);
        Ok(Raster {
            width,
            height,
            rgba,
            icc: raster.icc.clone(),
            exif: raster.exif.clone(),
            xmp: raster.xmp.clone(),
        })
    }

    /// Renders the straightened `crop` at `size`. The area of the oriented image it covers is
    /// first scaled close to the output scale, so the bilinear rotation neither aliases
    /// nor blurs.
    fn render_straightened(
        &self,
        raster: &Raster,
        crop @ (x, y, w, h): Rect,
        size: Option<(u32, u32)>,
    ) -> Result<Raster> {
        let frame = self.oriented((raster.width, raster.height));
        let (tw, th) = size.unwrap_or((w, h));
        let bounds @ (bx, by, bw, bh) = self.straightened_bounds(crop, frame);
        let (sx, sy) = (f64::from(w) / f64::from(tw), f64::from(h) / f64::from(th));
        let scale = (self.zoom(frame) / sx.min(sy)).min(1.0);
        let side = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
        let base = Self {
            crop: Some(bounds),
            rotate: self.rotate - self.straighten(),
            ..*self
        }
        .render(raster, Some((side(bw), side(bh))))?;
        let (width, height) = (base.width as usize, base.height as usize);
        let (fx, fy) = (width as f64 / f64::from(bw), height as f64 / f64::from(bh));
        let map = self.unstraighten(frame);
        // The base pixel under the center of output pixel (ox, oy), an affine map of both.
        let point = |ox: f64, oy: f64| {
            let (qx, qy) = map(
                f64::from(x) + (ox + 0.5) * sx,
                f64::from(y) + (oy + 0.5) * sy,
            );
            (
                (qx - f64::from(bx)) * fx - 0.5,
                (qy - f64::from(by)) * fy - 0.5,
            )
        };
        let (origin, right, down) = (point(0.0, 0.0), point(1.0, 0.0), point(0.0, 1.0));
        let (du, dv) = (
            (right.0 - origin.0, right.1 - origin.1),
            (down.0 - origin.0, down.1 - origin.1),
        );
        let pixels = base.rgba.as_chunks::<4>().0;
        let mut rgba = Vec::with_capacity(tw as usize * th as usize * 4);
        for oy in 0..th {
            let (u0, v0) = (
                origin.0 + f64::from(oy) * dv.0,
                origin.1 + f64::from(oy) * dv.1,
            );
            for ox in 0..tw {
                // The zoom keeps samples inside the frame, so clamping only absorbs rounding.
                let u = (u0 + f64::from(ox) * du.0).clamp(0.0, (width - 1) as f64);
                let v = (v0 + f64::from(ox) * du.1).clamp(0.0, (height - 1) as f64);
                let (x0, y0) = (u as usize, v as usize);
                let (x1, y1) = ((x0 + 1).min(width - 1), (y0 + 1).min(height - 1));
                let (fu, fv) = ((u - x0 as f64) as f32, (v - y0 as f64) as f32);
                // Weighting colors by alpha keeps transparent pixels from darkening edges.
                let mut sum = [0.0f32; 4];
                for (index, weight) in [
                    (y0 * width + x0, (1.0 - fu) * (1.0 - fv)),
                    (y0 * width + x1, fu * (1.0 - fv)),
                    (y1 * width + x0, (1.0 - fu) * fv),
                    (y1 * width + x1, fu * fv),
                ] {
                    let p = pixels[index];
                    let alpha = f32::from(p[3]) * weight;
                    for (s, c) in sum.iter_mut().zip(&p[..3]) {
                        *s += f32::from(*c) * alpha;
                    }
                    sum[3] += alpha;
                }
                let alpha = sum[3];
                let pixel = if alpha > 0.0 {
                    let [r, g, b, _] = sum.map(|c| (c / alpha).round() as u8);
                    [r, g, b, alpha.round() as u8]
                } else {
                    [0; 4]
                };
                rgba.extend_from_slice(&pixel);
            }
        }
        Ok(Raster {
            width: tw,
            height: th,
            rgba,
            ..base
        })
    }

    /// How much the straightened image is enlarged so that it fills `frame`.
    pub fn zoom(&self, (w, h): (u32, u32)) -> f64 {
        let (sin, cos) = (f64::from(self.straighten()) / 10.0).to_radians().sin_cos();
        // The frame corners must stay inside the rotated image.
        cos + sin.abs() * (f64::from(w) / f64::from(h)).max(f64::from(h) / f64::from(w))
    }

    /// Maps a point of the straightened `frame` back into the oriented image.
    fn unstraighten(&self, frame: (u32, u32)) -> impl Fn(f64, f64) -> (f64, f64) {
        let (sin, cos) = (f64::from(self.straighten()) / 10.0).to_radians().sin_cos();
        let zoom = self.zoom(frame);
        let (cx, cy) = (f64::from(frame.0) / 2.0, f64::from(frame.1) / 2.0);
        move |x, y| {
            let (dx, dy) = ((x - cx) / zoom, (y - cy) / zoom);
            (cx + dx * cos + dy * sin, cy - dx * sin + dy * cos)
        }
    }

    /// The area of the oriented image that the straightened `rect` shows, with a pixel of
    /// margin for interpolation.
    fn straightened_bounds(&self, (x, y, w, h): Rect, frame: (u32, u32)) -> Rect {
        let map = self.unstraighten(frame);
        let (x0, y0, x1, y1) = [(x, y), (x + w, y), (x, y + h), (x + w, y + h)]
            .into_iter()
            .map(|(px, py)| map(f64::from(px), f64::from(py)))
            .fold(
                (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
                |(x0, y0, x1, y1), (px, py)| (x0.min(px), y0.min(py), x1.max(px), y1.max(py)),
            );
        let low = |v: f64, end: u32| ((v.floor() - 1.0).max(0.0) as u32).min(end - 1);
        let high = |v: f64, start: u32, end: u32| ((v.ceil() + 1.0) as u32).clamp(start + 1, end);
        let (left, top) = (low(x0, frame.0), low(y0, frame.1));
        let (right, bottom) = (high(x1, left, frame.0), high(y1, top, frame.1));
        (left, top, right - left, bottom - top)
    }

    /// The map `[a, b, c, d, e, f]` taking a point of the unrotated source of `size` to the
    /// straightened frame that crops refer to, as `(a x + c y + e, b x + d y + f)`.
    pub fn frame_map(&self, size: (u32, u32)) -> [f64; 6] {
        let frame = self.oriented(size);
        let (fw, fh) = (f64::from(frame.0), f64::from(frame.1));
        // The source point of an oriented point, the continuous form of `orient`.
        let source = |x: f64, y: f64| {
            let mut point = (
                if self.flip_h { fw - x } else { x },
                if self.flip_v { fh - y } else { y },
            );
            let mut width = fw;
            for _ in 0..self.turns() {
                point = (point.1, width - point.0);
                width = if width == fw { fh } else { fw };
            }
            point
        };
        let (o, x, y) = (source(0.0, 0.0), source(1.0, 0.0), source(0.0, 1.0));
        // Turns and flips are orthogonal, so their inverse is the transpose.
        let (a, b, c, d) = (x.0 - o.0, y.0 - o.0, x.1 - o.1, y.1 - o.1);
        let (sin, cos) = (f64::from(self.straighten()) / 10.0).to_radians().sin_cos();
        let zoom = self.zoom(frame);
        // The inverse of `unstraighten` after the inverse of the orientation.
        let m = [
            zoom * (cos * a - sin * b),
            zoom * (sin * a + cos * b),
            zoom * (cos * c - sin * d),
            zoom * (sin * c + cos * d),
        ];
        let (cx, cy) = (fw / 2.0, fh / 2.0);
        [
            m[0],
            m[1],
            m[2],
            m[3],
            cx - m[0] * o.0 - m[2] * o.1 - zoom * (cos * cx - sin * cy),
            cy - m[1] * o.0 - m[3] * o.1 - zoom * (sin * cx + cos * cy),
        ]
    }

    /// The area of the unrotated source of `size` that the crop keeps.
    pub fn region(&self, size: (u32, u32)) -> Rect {
        let frame = self.oriented(size);
        let crop = self.crop.unwrap_or((0, 0, frame.0, frame.1));
        let crop = if self.straighten() == 0 {
            crop
        } else {
            self.straightened_bounds(crop, frame)
        };
        self.unorient(crop, size)
    }

    /// Maps a rectangle of the result back into the unrotated source of `size`.
    fn unorient(&self, (mut x, mut y, mut w, mut h): Rect, size: (u32, u32)) -> Rect {
        let (fw, fh) = self.oriented(size);
        if self.flip_h {
            x = fw - x - w;
        }
        if self.flip_v {
            y = fh - y - h;
        }
        // Each step undoes one clockwise turn of an image `width` wide.
        let mut width = fw;
        for _ in 0..self.turns() {
            (x, y, w, h) = (y, width - x - w, h, w);
            width = if width == fw { fh } else { fw };
        }
        (x, y, w, h)
    }

    /// Rotates and flips pixels of the unrotated size `(w, h)`.
    fn orient(&self, w: u32, h: u32, rgba: &[u8]) -> (u32, u32, Vec<u8>) {
        let turns = self.turns();
        if turns == 0 && !self.flip_h && !self.flip_v {
            return (w, h, rgba.to_vec());
        }
        let (ow, oh) = self.oriented((w, h));
        // The source pixel of output pixel (x, y), as an affine map of both.
        let source = |x: i64, y: i64| {
            let (mut x, mut y) = (x, y);
            if self.flip_h {
                x = i64::from(ow) - 1 - x;
            }
            if self.flip_v {
                y = i64::from(oh) - 1 - y;
            }
            let mut width = i64::from(ow);
            for _ in 0..turns {
                let height = if width == i64::from(ow) {
                    i64::from(oh)
                } else {
                    i64::from(ow)
                };
                (x, y) = (y, width - 1 - x);
                width = height;
            }
            y * i64::from(w) + x
        };
        let origin = source(0, 0);
        let (dx, dy) = (source(1, 0) - origin, source(0, 1) - origin);
        let pixels = rgba.as_chunks::<4>().0;
        let mut out = Vec::with_capacity(pixels.len() * 4);
        for row in 0..i64::from(oh) {
            let mut index = origin + row * dy;
            for _ in 0..ow {
                out.extend_from_slice(&pixels[index as usize]);
                index += dx;
            }
        }
        (ow, oh, out)
    }

    /// Adjusts brightness, contrast and saturation of straight RGBA, keeping alpha.
    pub fn tone(&self, raster: &mut Raster) {
        if (self.brightness, self.contrast, self.saturation) == (0, 0, 0) {
            return;
        }
        let offset = f32::from(self.brightness) / 250.0;
        let gain = ((100.0 + f32::from(self.contrast)) / 100.0).powi(2);
        let lut: [u8; 256] = std::array::from_fn(|v| {
            let v = (v as f32 / 255.0 - 0.5) * gain + 0.5 + offset;
            (v.clamp(0.0, 1.0) * 255.0).round() as u8
        });
        let saturation = 256 + i32::from(self.saturation) * 256 / 100;
        for p in raster.rgba.as_chunks_mut::<4>().0 {
            let [r, g, b] = [lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize]];
            if saturation == 256 {
                (p[0], p[1], p[2]) = (r, g, b);
                continue;
            }
            let luma = (i32::from(r) * 54 + i32::from(g) * 183 + i32::from(b) * 19 + 128) >> 8;
            for (c, v) in p.iter_mut().zip([r, g, b]) {
                *c = (luma + (((i32::from(v) - luma) * saturation) >> 8)).clamp(0, 255) as u8;
            }
        }
    }
}

/// The nearest quarter turn to `rotate`, from -2 to 2, breaking 45° ties consistently.
fn quarter(rotate: i16) -> i16 {
    (i32::from(rotate) + 450).div_euclid(900) as i16
}

/// Edits with bounded undo and redo.
#[derive(Default)]
pub struct History {
    pub current: EditState,
    undo: Vec<EditState>,
    redo: Vec<EditState>,
}
impl History {
    const DEPTH: usize = 100;
    /// Records the current state so later direct changes undo together.
    pub fn checkpoint(&mut self) {
        if self.undo.len() == Self::DEPTH {
            self.undo.remove(0);
        }
        self.undo.push(self.current);
        self.redo.clear();
    }
    /// Applies `edit` as one undoable step, returning whether it changed anything.
    pub fn change(&mut self, edit: impl FnOnce(&mut EditState)) -> bool {
        let before = self.current;
        edit(&mut self.current);
        if self.current == before {
            return false;
        }
        let after = std::mem::replace(&mut self.current, before);
        self.checkpoint();
        self.current = after;
        true
    }
    /// Returns to the last checkpoint and drops it, discarding direct changes since then.
    pub fn rollback(&mut self) {
        if let Some(state) = self.undo.pop() {
            self.current = state;
        }
    }
    /// Steps back to the last different state, returning whether one existed.
    pub fn undo(&mut self) -> bool {
        Self::step(&mut self.current, &mut self.undo, &mut self.redo)
    }
    pub fn redo(&mut self) -> bool {
        Self::step(&mut self.current, &mut self.redo, &mut self.undo)
    }
    fn step(current: &mut EditState, from: &mut Vec<EditState>, to: &mut Vec<EditState>) -> bool {
        while let Some(state) = from.pop() {
            if state != *current {
                to.push(std::mem::replace(current, state));
                return true;
            }
        }
        false
    }
    pub fn reset(&mut self) -> bool {
        self.change(|s| *s = EditState::default())
    }
}
