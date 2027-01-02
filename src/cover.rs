//! Cover pictures. The cache keeps a JPEG of at most 1000 x 1000 (embedded covers are often
//! 3000 pixels wide and several MB), one for all songs that share it, and the windows get copies in exactly the size they show:
//! the renderer holds a picture uncompressed for as long as it is on screen, once more for
//! every place that shows it, and scales big ones down roughly.

use std::fs;
use std::io::Cursor;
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

use crate::library::hash_bytes;

const MAX_SIDE: u32 = 1000;
const QUALITY: u8 = 90;
/// A PNG or WebP above this becomes a JPEG even when it is small enough in pixels.
const MAX_LOSSLESS_BYTES: u64 = 600 * 1024;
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

/// The cached cover of a song; `stem` is the song's place in the cache. Songs with the same
/// cover share one file, named after its content: `<stem>.ref` says which.
pub fn cached(stem: &Path) -> Option<PathBuf> {
    let shared = || {
        let name = fs::read_to_string(stem.with_extension("ref")).ok()?;
        Some(stem.with_file_name(name)).filter(|f| f.is_file())
    };
    shared().or_else(|| {
        // a file of its own, saved by an older version
        let own = EXTS.iter().map(|e| stem.with_extension(e)).find(|f| f.is_file())?;
        adopt(&own).or_else(shared).or(Some(own))
    })
}

/// Caches a song's cover, made smaller if need be, and returns its file.
pub fn save(stem: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let small = shrink(bytes);
    let bytes = small.as_deref().unwrap_or(bytes);
    let name = format!("cover-{:016x}-{:x}.{}", hash_bytes(bytes), bytes.len(), ext(bytes)?);
    let file = stem.with_file_name(&name);
    fs::create_dir_all(file.parent()?).ok()?;
    if !file.is_file() {
        write(&file, bytes)?;
    }
    write(&stem.with_extension("ref"), name.as_bytes())?;
    Some(file)
}

/// Turns a song's own file into a shared one.
fn adopt(own: &Path) -> Option<PathBuf> {
    let file = save(own, &fs::read(own).ok()?)?;
    let _ = fs::remove_file(own);
    Some(file)
}

/// All or nothing, also while the mini player writes the same file.
fn write(file: &Path, bytes: &[u8]) -> Option<()> {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let tmp = file.with_extension(format!("{}-{n}.tmp", std::process::id()));
    let ok = fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, file).is_ok();
    if !ok {
        let _ = fs::remove_file(&tmp);
    }
    ok.then_some(())
}

const EXTS: [&str; 4] = ["png", "jpg", "webp", "gif"];

/// The real format, from the first bytes.
fn ext(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes).ok()? {
        ImageFormat::Png => Some("png"),
        ImageFormat::Jpeg => Some("jpg"),
        ImageFormat::WebP => Some("webp"),
        ImageFormat::Gif => Some("gif"),
        _ => None,
    }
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

/// Goes through the covers an older version cached, once; `moved(old, new)` is told where
/// they are now. Takes its time, on its own thread.
pub fn tidy(dir: &Path, moved: impl Fn(PathBuf, PathBuf)) {
    let done = dir.join("shared");
    if done.exists() {
        return;
    }
    let files: Vec<PathBuf> =
        fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    for own in files {
        let name = own.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let picture = EXTS.iter().any(|e| own.extension().is_some_and(|x| x == *e));
        if !picture || name.starts_with("cover-") {
            continue;
        }
        if let Some(new) = adopt(&own) {
            moved(own, new);
        }
        std::thread::sleep(Duration::from_millis(10));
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
    fn songs_share_equal_covers() {
        let dir = std::env::temp_dir().join(format!("sp-covers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let names = || {
            let mut n: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            n.sort();
            n
        };
        let big = picture(1500, 1500, ImageFormat::Png);
        let other = picture(300, 300, ImageFormat::Jpeg);

        assert!(cached(&dir.join("a")).is_none());
        let a = save(&dir.join("a"), &big).unwrap();
        assert_eq!(cached(&dir.join("a")), Some(a.clone()));
        assert_eq!(image::image_dimensions(&a).unwrap(), (1000, 1000));
        assert!(save(&dir.join("x"), b"<html>").is_none());

        // files of an older version, one per song: on use ...
        fs::write(dir.join("b.png"), &big).unwrap();
        assert_eq!(cached(&dir.join("b")), Some(a.clone()));
        // ... and all of them once
        fs::write(dir.join("c.png"), &big).unwrap();
        fs::write(dir.join("d.jpg"), &other).unwrap();
        let moved = Mutex::new(Vec::new());
        tidy(&dir, |old, new| moved.lock().unwrap().push((old, new)));
        let d = cached(&dir.join("d")).unwrap();
        let mut moved = moved.into_inner().unwrap();
        moved.sort();
        assert_eq!(moved, [(dir.join("c.png"), a.clone()), (dir.join("d.jpg"), d.clone())]);
        assert_eq!(fs::read(&d).unwrap(), other);
        assert_eq!(cached(&dir.join("c")), Some(a.clone()));
        let rest = names();
        assert_eq!(rest.len(), 7, "{rest:?}"); // two pictures, four songs, the mark
        // a lost picture is fetched again
        fs::remove_file(&a).unwrap();
        assert!(cached(&dir.join("a")).is_none());

        // in the sizes the windows show; a small cover is not scaled up
        let a = save(&dir.join("a"), &big).unwrap();
        let [art, thumb] = load(&a, [375, 65]).unwrap();
        assert_eq!((art.width(), thumb.height()), (375, 65));
        assert_eq!(load(&d, [600]).unwrap()[0].width(), 300);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `SP_COVERS=<copy of a real cache>`: what tidying it brings.
    #[test]
    #[ignore]
    fn tidy_a_real_cache() {
        let dir = PathBuf::from(std::env::var_os("SP_COVERS").unwrap());
        let size = || {
            let all = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().metadata().unwrap().len());
            all.fold((0, 0), |(n, sum), len| (n + 1, sum + len))
        };
        let (before, songs, start) = (size(), AtomicU32::new(0), std::time::Instant::now());
        tidy(&dir, |old, new| {
            assert!(load(&new, [300, 52]).is_some(), "{new:?}");
            assert_eq!(cached(&old.with_extension("")), Some(new));
            songs.fetch_add(1, Ordering::Relaxed);
        });
        let pictures = fs::read_dir(&dir).unwrap().filter(|e| {
            e.as_ref().unwrap().file_name().to_string_lossy().starts_with("cover-")
        });
        println!("{before:?} -> {:?}, {songs:?} songs, {} pictures, {:?}", size(), pictures.count(), start.elapsed());
    }
}
