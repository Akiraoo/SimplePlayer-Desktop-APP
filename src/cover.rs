//! Cover pictures. The cache keeps a JPEG of at most 1000 x 1000 (embedded covers are often
//! 3000 pixels wide and several MB), and the windows get copies in exactly the size they show:
//! the renderer holds a picture uncompressed for as long as it is on screen, once more for
//! every place that shows it, and scales big ones down roughly.

use std::fs::{self, File};
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use fast_image_resize::{images::Image, PixelType, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader,
    RgbaImage,
};
use slint::{Rgba8Pixel, SharedPixelBuffer};

const MAX_SIDE: u32 = 1000;
const QUALITY: u8 = 90;
/// A PNG or WebP above this becomes a JPEG even when it is small enough in pixels.
const MAX_LOSSLESS_BYTES: u64 = 600 * 1024;
/// Cached files below this are not worth a look.
const MIN_BYTES: u64 = 150 * 1024;
/// Bigger pictures are kept as they are (4 bytes per pixel while decoding).
const MAX_PIXELS: u64 = 100_000_000;

/// Sides of the big picture (the detached player's, 300 px) and of the small one in the dock,
/// in logical pixels.
pub const ART: f32 = 300.0;
pub const THUMB: f32 = 52.0;
/// The mini player's only one.
pub const MINI: f32 = 84.0;

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

fn too_big((w, h): (u32, u32), format: Option<ImageFormat>, bytes: u64) -> bool {
    w > MAX_SIDE
        || h > MAX_SIDE
        || (format != Some(ImageFormat::Jpeg) && bytes > MAX_LOSSLESS_BYTES)
}

/// True if the cached file should be made smaller. Reads only its start; never true for what
/// [`shrink`] made.
fn file_too_big(path: &Path) -> bool {
    let Ok(bytes) = fs::metadata(path).map(|m| m.len()) else { return false };
    if bytes < MIN_BYTES {
        return false;
    }
    let Ok(file) = File::open(path) else { return false };
    let Ok(reader) = ImageReader::new(BufReader::new(file)).with_guessed_format() else {
        return false;
    };
    let format = reader.format();
    reader.into_dimensions().is_ok_and(|size| too_big(size, format, bytes))
}

/// The cover cut to its central square, as the app shows it, and scaled down to
/// 1000 x 1000. None = keep the original: small enough already, or not readable here.
pub fn shrink(bytes: &[u8]) -> Option<Vec<u8>> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let format = reader.format();
    let mut decoder = reader.into_decoder().ok()?;
    let size = decoder.dimensions();
    if !too_big(size, format, bytes.len() as u64) || size.0 as u64 * size.1 as u64 > MAX_PIXELS {
        return None;
    }
    // a wide-gamut picture needs its profile to keep its colours (a CMYK one no longer fits)
    let profile = decoder.icc_profile().ok().flatten().filter(|p| p.get(16..20) == Some(b"RGB "));
    let rgba = on_white(decode(decoder)?);
    let side = size.0.min(size.1).min(MAX_SIDE);
    let small = square(rgba, side)?;
    let rgb: Vec<u8> = small.buffer().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();

    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, QUALITY);
    if let Some(p) = profile {
        let _ = encoder.set_icc_profile(p);
    }
    encoder.write_image(&rgb, side, side, ExtendedColorType::Rgb8).ok()?;
    Some(out)
}

fn decode(mut decoder: impl ImageDecoder) -> Option<DynamicImage> {
    let orientation = decoder.orientation().ok();
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(o) = orientation {
        picture.apply_orientation(o);
    }
    Some(picture)
}

/// The central square of `picture`, `side` pixels wide.
fn square(picture: RgbaImage, side: u32) -> Option<Image<'static>> {
    let (w, h) = picture.dimensions();
    let from = Image::from_vec_u8(w, h, picture.into_raw(), PixelType::U8x4).ok()?;
    let mut to = Image::new(side, side, PixelType::U8x4);
    let options = ResizeOptions::new().fit_into_destination(Some((0.5, 0.5)));
    Resizer::new().resize(&from, &mut to, &options).ok()?;
    Some(to)
}

/// JPEG has no transparency.
fn on_white(picture: DynamicImage) -> RgbaImage {
    let see_through = picture.color().has_alpha();
    let mut rgba = picture.into_rgba8();
    if see_through {
        for p in rgba.pixels_mut() {
            let a = p.0[3] as u32;
            p.0 = p.0.map(|c| ((c as u32 * a + 255 * (255 - a) + 127) / 255) as u8);
        }
    }
    rgba
}

/// Makes a cached file smaller if it was saved by an older version. Returns where it is now
/// (a PNG becomes a JPEG).
pub fn shrink_file(file: PathBuf) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    if !file_too_big(&file) {
        return file;
    }
    let Some(small) = fs::read(&file).ok().and_then(|bytes| shrink(&bytes)) else {
        return file;
    };
    let new = file.with_extension("jpg");
    let tmp = file.with_extension(format!("{}.tmp", N.fetch_add(1, Ordering::Relaxed)));
    if fs::write(&tmp, small).is_err() || fs::rename(&tmp, &new).is_err() {
        let _ = fs::remove_file(&tmp);
        return file;
    }
    if new != file {
        let _ = fs::remove_file(&file);
    }
    new
}

/// Goes through the covers an older version cached, once; `moved(old, new)` is told about
/// files that changed their name. Takes its time, on its own thread.
pub fn tidy(dir: &Path, moved: impl Fn(PathBuf, PathBuf)) {
    let done = dir.join("small");
    if done.exists() {
        return;
    }
    for file in fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        if !file_too_big(&file) {
            continue;
        }
        let new = shrink_file(file.clone());
        if new != file {
            moved(file, new);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::create_dir_all(dir);
    let _ = fs::write(done, "");
}

/// The cover in each of `sides` (pixels), decoded once. Never scaled up.
pub fn load<const N: usize>(file: &Path, sides: [u32; N]) -> Option<[Pixels; N]> {
    let reader = ImageReader::open(file).ok()?.with_guessed_format().ok()?;
    let picture = decode(reader.into_decoder().ok()?)?.into_rgba8();
    let most = picture.width().min(picture.height());
    let mut out = [(); N].map(|_| Pixels::new(0, 0));
    for (out, side) in out.iter_mut().zip(sides) {
        let side = side.clamp(1, most);
        *out = Pixels::clone_from_slice(square(picture.clone(), side)?.buffer(), side, side);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use image::{Rgb, RgbImage};

    /// Red to the left, blue to the right, a green square in the middle, as big as the
    /// picture is high.
    fn picture(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let edge = (w - h.min(w)) / 2;
        let img = RgbImage::from_fn(w, h, |x, _| match x {
            x if x < edge => Rgb([255, 0, 0]),
            x if x >= w - edge => Rgb([0, 0, 255]),
            _ => Rgb([0, 200, 0]),
        });
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn big_covers_become_1000_square() {
        for (w, h, format, side) in [
            (3000, 3000, ImageFormat::Jpeg, 1000),
            (3000, 1500, ImageFormat::Png, 1000),
            (1280, 720, ImageFormat::WebP, 720),
        ] {
            let small = shrink(&picture(w, h, format)).unwrap();
            assert_eq!(image::guess_format(&small).unwrap(), ImageFormat::Jpeg);
            let small = image::load_from_memory(&small).unwrap().into_rgb8();
            assert_eq!(small.dimensions(), (side, side));
            for x in [8, side / 2, side - 9] {
                let [r, g, b] = small.get_pixel(x, side / 2).0;
                assert!(r < 12 && g.abs_diff(200) < 12 && b < 12, "{x}: {r} {g} {b}");
            }
        }
        assert!(shrink(&picture(1000, 1000, ImageFormat::Png)).is_none());
        assert!(shrink(&[0xFF, 0xD8, 1, 2, 3]).is_none());
    }

    #[test]
    fn old_cache_is_tidied_once() {
        let dir = std::env::temp_dir().join(format!("sp-covers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // noise, so that the files are worth a look
        let mut n = 1u32;
        let noise = RgbImage::from_fn(1500, 1500, |_, _| {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            Rgb([(n >> 24) as u8, 100, 100])
        });
        noise.save(dir.join("a.png")).unwrap();
        noise.save(dir.join("b.jpg")).unwrap();
        fs::write(dir.join("c.jpg"), picture(300, 300, ImageFormat::Jpeg)).unwrap();
        let moved = Mutex::new(Vec::new());
        tidy(&dir, |old, new| moved.lock().unwrap().push((old, new)));
        assert_eq!(*moved.lock().unwrap(), [(dir.join("a.png"), dir.join("a.jpg"))]);
        let mut names: Vec<_> =
            fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["a.jpg", "b.jpg", "c.jpg", "small"]);
        for (name, side) in [("a.jpg", 1000), ("b.jpg", 1000), ("c.jpg", 300)] {
            assert_eq!(image::image_dimensions(dir.join(name)).unwrap(), (side, side));
        }
        // in the sizes the windows show; a small cover is not scaled up
        let [art, thumb] = load(&dir.join("a.jpg"), [375, 65]).unwrap();
        assert_eq!((art.width(), thumb.height()), (375, 65));
        assert_eq!(load(&dir.join("c.jpg"), [600]).unwrap()[0].width(), 300);
        let _ = fs::remove_dir_all(&dir);
    }
}
