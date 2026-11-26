//! Background removal with a local ONNX segmentation model.
use crate::{Result, encode::Raster};
use fast_image_resize::{
    PixelType::U8x4,
    ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, Once,
        atomic::{AtomicU64, Ordering},
    },
};
use tract_onnx::{prelude::*, tract_hir::infer::Factoid};

/// BRIA RMBG-1.4, which tract runs about three times faster than its quantized variant.
const URL: &str = "https://huggingface.co/briaai/RMBG-1.4/resolve/da1d078376e6691105a5530a374a010627fc60b5/onnx/model.onnx";
const SHA256: &str = "8cafcf770b06757c4eaced21b1a88e57fd2b66de01b8045f35f01535ba742e0f";
pub const BYTES: u64 = 176_153_355;
const NAME: &str = "rmbg-1.4.onnx";

fn model_dir() -> Result<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))
        .ok_or("cannot find a cache folder for the model")?;
    Ok(cache.join("perch/models"))
}

/// Only verified downloads are renamed into place.
fn complete(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.len() == BYTES)
}

/// Returns the default model when it is already downloaded.
pub fn cached_model() -> Result<Option<PathBuf>> {
    let path = model_dir()?.join(NAME);
    Ok(complete(&path).then_some(path))
}

/// Returns the default model, downloading it into the cache first when missing and
/// reporting the bytes received and expected.
pub fn default_model(progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf> {
    let dir = model_dir()?;
    let path = dir.join(NAME);
    // Serialize in-process downloads so concurrent windows share one transfer.
    static DOWNLOAD_LOCK: Mutex<()> = Mutex::new(());
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let _guard = DOWNLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if complete(&path) {
        return Ok(path);
    }
    fs::create_dir_all(&dir)?;
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{NAME}.{}.{seq}.tmp", std::process::id()));
    let result = download(&temp, progress).and_then(|()| Ok(fs::rename(&temp, &path)?));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map(|()| path)
}

fn download(temp: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    let response = ureq::get(URL).call()?;
    let total = response.body().content_length().unwrap_or(BYTES);
    let mut body = response.into_body().into_reader();
    let mut file = File::create(temp)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0; 256 * 1024];
    let mut received = 0;
    progress(0, total);
    loop {
        let n = body.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        file.write_all(&buffer[..n])?;
        received += n as u64;
        progress(received, total);
    }
    let digest: String = hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if digest != SHA256 {
        return Err("the downloaded model has the wrong checksum".into());
    }
    file.sync_all()?;
    Ok(())
}

/// A segmentation model taking RGB in -0.5 to 0.5, like RMBG-1.4 and IS-Net, and returning
/// a foreground mask.
pub struct Model {
    plan: Arc<TypedRunnableModel>,
    size: (usize, usize),
}
impl Model {
    pub fn load(path: &Path) -> Result<Self> {
        static THREADS: Once = Once::new();
        THREADS.call_once(|| {
            let n = std::thread::available_parallelism().map_or(1, |n| n.get());
            tract_linalg::multithread::set_default_executor(
                tract_linalg::multithread::Executor::multithread(n),
            );
        });
        // Exported value info can name a batch symbol that conflicts with the fixed input.
        let mut model = tract_onnx::onnx()
            .with_ignore_value_info(true)
            .model_for_path(path)?;
        // Dynamic sides take the 1024 pixels these models are trained at.
        let dims = (model.input_fact(0)?.shape.dims())
            .map(|d| {
                d.concretize()
                    .and_then(|d| d.to_i64().ok())
                    .and_then(|d| usize::try_from(d).ok())
            })
            .collect::<Vec<_>>();
        let side = |i: usize| dims.get(i).copied().flatten().unwrap_or(1024);
        let size = (side(3), side(2));
        model.set_input_fact(0, f32::fact([1, 3, size.1, size.0]).into())?;
        let plan = model.into_optimized()?.into_runnable()?;
        Ok(Self { plan, size })
    }

    /// Multiplies the alpha of `raster` by the foreground mask.
    pub fn cut(&self, raster: &mut Raster) -> Result<()> {
        let (w, h) = (self.size.0 as u32, self.size.1 as u32);
        let mut small = Image::new(w, h, U8x4);
        Resizer::new().resize(
            &ImageRef::new(raster.width, raster.height, &raster.rgba, U8x4)?,
            &mut small,
            None,
        )?;
        let mut small = Raster {
            width: w,
            height: h,
            rgba: small.into_vec(),
            icc: raster.icc.clone(),
            exif: None,
            xmp: None,
        };
        // The models were trained on sRGB photos.
        small.convert_srgb()?;
        let plane = self.size.0 * self.size.1;
        let mut input = vec![0f32; 3 * plane];
        for (i, p) in small.rgba.as_chunks::<4>().0.iter().enumerate() {
            for c in 0..3 {
                input[c * plane + i] = f32::from(p[c]) / 255.0 - 0.5;
            }
        }
        let input = Tensor::from_shape(&[1, 3, self.size.1, self.size.0], &input)?;
        let output = self.plan.run(tvec!(input.into()))?;
        let shape = output[0].shape();
        let (mh, mw) = match shape {
            [1, 1, h, w] | [1, h, w] | [h, w] if *h > 0 && *w > 0 => (*h, *w),
            _ => return Err(format!("unsupported model output shape {shape:?}").into()),
        };
        let mask_plane = mh
            .checked_mul(mw)
            .ok_or("model output mask dimensions overflow")?;
        let output = output[0].try_as_plain_ram()?.as_slice::<f32>()?;
        let output = output
            .get(..mask_plane)
            .ok_or("the model returned too small a mask")?;
        // The reference pipelines stretch the mask to the full range.
        let (min, max) =
            (output.iter()).fold((f32::MAX, f32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
        let range = (max - min).max(f32::EPSILON);
        let mask: Vec<u8> = (output.iter())
            .flat_map(|&v| [((v - min) / range * 255.0).round() as u8; 4])
            .collect();
        let mut full = Image::new(raster.width, raster.height, U8x4);
        Resizer::new().resize(
            &ImageRef::new(u32::try_from(mw)?, u32::try_from(mh)?, &mask, U8x4)?,
            &mut full,
            &ResizeOptions::new().use_alpha(false),
        )?;
        let full = full.into_vec();
        for (p, m) in (raster.rgba.as_chunks_mut::<4>().0.iter_mut()).zip(full.as_chunks::<4>().0) {
            p[3] = ((u32::from(p[3]) * u32::from(m[0]) + 127) / 255) as u8;
        }
        Ok(())
    }
}

/// Crops to the visible pixels.
pub fn trim(raster: &mut Raster) {
    let width = raster.width as usize;
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    for (i, p) in raster.rgba.as_chunks::<4>().0.iter().enumerate() {
        // Faint mask noise in the background would otherwise keep the whole frame.
        if p[3] > 8 {
            let (x, y) = (i % width, i / width);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
        }
    }
    if x0 == usize::MAX || (x1 - x0, y1 - y0) == (width, raster.height as usize) {
        return;
    }
    let mut rgba = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for row in y0..y1 {
        rgba.extend_from_slice(&raster.rgba[(row * width + x0) * 4..(row * width + x1) * 4]);
    }
    (raster.width, raster.height, raster.rgba) = ((x1 - x0) as u32, (y1 - y0) as u32, rgba);
}
