//! Чтение картинок. Результат — BGRA, как ждёт GPUI.
//!
//! Обычный просмотр держит в памяти только копию размером с окно ([`load`] с `target`),
//! оригинал читается отдельно и лишь при приближении.

use std::fs::File;
use std::io::{BufReader, Read as _, Seek as _};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail};
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use futures::SinkExt as _;
use futures::channel::mpsc;
use image::codecs::gif::GifDecoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use resvg::{tiny_skia, usvg};

use crate::{avif, raw};

/// Предел памяти на одну картинку: защита от «бомб» с огромными размерами в заголовке.
const MAX_BYTES: u64 = 2 << 30;
/// Больше этой стороны не бывает ни одна наша текстура (минимум, который обещает wgpu).
pub const MAX_TEXTURE: u32 = 8192;
/// Во сколько пикселей по длинной стороне рисуется SVG при приближении.
const SVG_FULL: f32 = 4096.0;

pub struct Loaded {
    /// Пиксели BGRA; при заданном `target` — уменьшенные.
    pub pixels: RgbaImage,
    /// Размер оригинала с учётом поворота из EXIF.
    pub full: (u32, u32),
    /// Размер, который называем пользователю: у SVG он меньше отрисованного.
    pub nominal: (u32, u32),
    pub animated: bool,
}

/// `target` — физический размер окна; `None` — оригинал. `turns` — четверти оборота по часовой.
pub fn load(path: &Path, target: Option<(u32, u32)>, turns: u8) -> anyhow::Result<Loaded> {
    // Декодеры чужие: паника на битом файле должна стать обычной ошибкой.
    std::panic::catch_unwind(|| load_inner(path, target, turns))
        .unwrap_or_else(|_| bail!("decoder panicked"))
}

fn load_inner(path: &Path, target: Option<(u32, u32)>, turns: u8) -> anyhow::Result<Loaded> {
    let swap = |(w, h): (u32, u32), yes: bool| if yes { (h, w) } else { (w, h) };
    // Поворот делается последним, поэтому рамку поворачиваем заранее.
    let target = target.map(|t| swap(t, turns % 2 == 1));

    let (rgba, full, nominal, animated) = if is_svg(path) {
        let (img, full, nominal) = load_svg(path, target)?;
        (img, full, nominal, false)
    } else {
        let (img, full, animated) = load_raster(path, target)?;
        (img, full, full, animated)
    };
    let mut img = match turns % 4 {
        1 => image::imageops::rotate90(&rgba),
        2 => image::imageops::rotate180(&rgba),
        3 => image::imageops::rotate270(&rgba),
        _ => rgba,
    };
    to_bgra(&mut img);
    Ok(Loaded {
        pixels: img,
        full: swap(full, turns % 2 == 1),
        nominal: swap(nominal, turns % 2 == 1),
        animated,
    })
}

pub fn to_bgra(img: &mut RgbaImage) {
    for px in img.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

fn load_raster(
    path: &Path,
    target: Option<(u32, u32)>,
) -> anyhow::Result<(RgbaImage, (u32, u32), bool)> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 12];
    let n = file.read(&mut head)?;
    file.rewind()?;

    let is_jxl = head[..n].starts_with(&[0xff, 0x0a]) || head[..n].starts_with(b"\0\0\0\x0cJXL ");
    // Размер снимка, если декодер отдал копию поменьше.
    let mut original = None;
    let (mut image, profile, orientation, animated) = if is_jxl {
        let decoder = jxl_oxide::integration::JxlDecoder::new(file)?;
        let (image, profile, orientation) = read(decoder)?;
        (image, profile, orientation, false)
    } else if avif::is_avif(&head[..n]) {
        let a = avif::load(std::fs::read(path)?, MAX_BYTES)?;
        (a.image.into(), a.profile, a.orientation, a.animated)
    } else if raw::is_raw(path) {
        let raw = raw::load(path)?;
        original = Some(raw.full);
        (raw.image, None, raw.orientation, false)
    } else {
        let mut reader = ImageReader::open(path)?.with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_BYTES);
        reader.limits(limits);
        let format = reader.format();
        let (image, profile, orientation) = read(reader.into_decoder()?)?;
        let animated = format.is_some_and(|f| is_animated(path, f));
        (image, profile, orientation, animated)
    };

    let turned = matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    let loaded = (image.width(), image.height());
    let mut full = original.unwrap_or(loaded);
    // Уменьшаем до остальных шагов: дальше работаем уже с маленькой картинкой.
    if let Some((tw, th)) = target {
        let (tw, th) = if turned { (th, tw) } else { (tw, th) };
        let size = fit(loaded, (tw, th));
        if size != loaded {
            image = resize(&image, size)?;
        }
    }
    image.apply_orientation(orientation);
    if turned {
        full = (full.1, full.0);
    }
    let mut rgba = image.into_rgba8();
    if let Some(profile) = profile {
        apply_profile(&mut rgba, &profile);
    }
    Ok((rgba, full, animated))
}

type Source = (DynamicImage, Option<ColorProfile>, Orientation);

fn read(mut d: impl ImageDecoder) -> anyhow::Result<Source> {
    if d.total_bytes() > MAX_BYTES {
        bail!("image is too large");
    }
    // Непонятный профиль не ошибка: показываем как sRGB.
    let icc = d.icc_profile().unwrap_or(None);
    let profile = icc.and_then(|icc| ColorProfile::new_from_slice(&icc).ok());
    let orientation = d.orientation().unwrap_or(Orientation::NoTransforms);
    Ok((DynamicImage::from_decoder(d)?, profile, orientation))
}

/// Размер картинки, вписанной в рамку; увеличения нет.
fn fit(image: (u32, u32), target: (u32, u32)) -> (u32, u32) {
    let scale = (target.0 as f64 / image.0 as f64)
        .min(target.1 as f64 / image.1 as f64)
        .min(1.0);
    let side = |v: u32| ((v as f64 * scale).round() as u32).clamp(1, MAX_TEXTURE);
    (side(image.0), side(image.1))
}

fn resize(src: &DynamicImage, (w, h): (u32, u32)) -> anyhow::Result<DynamicImage> {
    let mut dst = DynamicImage::new(w, h, src.color());
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
    Resizer::new().resize(src, &mut dst, &options)?;
    Ok(dst)
}

/// Приводит цвета к sRGB (Display P3 с телефонов, Adobe RGB с камер).
fn apply_profile(img: &mut RgbaImage, src: &ColorProfile) {
    if src.color_space != DataColorSpace::Rgb {
        return;
    }
    let srgb = ColorProfile::new_srgb();
    let options = TransformOptions::default();
    if let Ok(t) = src.create_transform_8bit(Layout::Rgba, &srgb, Layout::Rgba, options) {
        // Построчно, чтобы не держать вторую копию целиком.
        let stride = img.width() as usize * 4;
        let mut row = vec![0; stride];
        for line in img.chunks_exact_mut(stride) {
            if t.transform(line, &mut row).is_err() {
                return;
            }
            line.copy_from_slice(&row);
        }
    }
}

fn is_svg(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"))
}

/// Пиксели, размер крупной отрисовки и размер из самого файла.
type Svg = (RgbaImage, (u32, u32), (u32, u32));

fn load_svg(path: &Path, target: Option<(u32, u32)>) -> anyhow::Result<Svg> {
    let mut options = usvg::Options {
        resources_dir: path.parent().map(Into::into),
        ..Default::default()
    };
    let data = std::fs::read(path)?;
    let data = if data.starts_with(&[0x1f, 0x8b]) {
        usvg::decompress_svgz(&data)?
    } else {
        data
    };
    // Обход системных шрифтов дорогой — только если в файле есть текст.
    if data.windows(5).any(|w| w == b"<text") {
        options.font_family = "Noto Sans".into();
        let fonts = options.fontdb_mut();
        fonts.load_system_fonts();
        fonts.set_sans_serif_family("Noto Sans");
        fonts.set_serif_family("Noto Serif");
        fonts.set_monospace_family("DejaVu Sans Mono");
    }
    let tree = usvg::Tree::from_data(&data, &options)?;
    let size = tree.size();
    // Вектор резкий на любом масштабе: «оригиналом» считаем крупную отрисовку.
    let k = (SVG_FULL / size.width().max(size.height())).max(1.0);
    let full = (
        ((size.width() * k).round() as u32).max(1),
        ((size.height() * k).round() as u32).max(1),
    );
    let (w, h) = fit(full, target.unwrap_or((MAX_TEXTURE, MAX_TEXTURE)));
    let mut pixmap = tiny_skia::Pixmap::new(w, h).context("empty svg")?;
    let transform =
        tiny_skia::Transform::from_scale(w as f32 / size.width(), h as f32 / size.height());
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let mut data = pixmap.take();
    for px in data.as_chunks_mut::<4>().0 {
        let a = u32::from(px[3]);
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = (u32::from(*c) * 255 / a).min(255) as u8;
            }
        }
    }
    let img = RgbaImage::from_raw(w, h, data).context("svg buffer")?;
    let nominal = size.to_int_size();
    Ok((img, full, (nominal.width(), nominal.height())))
}

fn is_animated(path: &Path, format: image::ImageFormat) -> bool {
    let Ok(file) = File::open(path).map(BufReader::new) else {
        return false;
    };
    match format {
        // Один ли кадр в GIF, станет ясно при проигрывании.
        image::ImageFormat::Gif => true,
        image::ImageFormat::WebP => WebPDecoder::new(file).is_ok_and(|d| d.has_animation()),
        image::ImageFormat::Png => {
            PngDecoder::new(file).is_ok_and(|d| d.is_apng().unwrap_or(false))
        }
        _ => false,
    }
}

pub type AnimationFrame = (RgbaImage, Duration);

/// Проигрывает анимацию по кругу в своём потоке. В памяти — пара кадров, а не вся анимация:
/// канал ограничен, поток ждёт, пока кадр покажут, и завершается вместе с получателем.
pub fn animate(path: &Path, turns: u8) -> mpsc::Receiver<AnimationFrame> {
    let (mut tx, rx) = mpsc::channel(0);
    let path = path.to_owned();
    std::thread::spawn(move || {
        loop {
            let Ok(frames) = open_frames(&path) else {
                return;
            };
            let mut count = 0;
            for frame in frames {
                let Ok((mut img, delay)) = frame else { break };
                // Как в браузерах: слишком маленькая задержка значит «по умолчанию».
                let delay = if delay < Duration::from_millis(20) {
                    Duration::from_millis(100)
                } else {
                    delay
                };
                img = match turns % 4 {
                    1 => image::imageops::rotate90(&img),
                    2 => image::imageops::rotate180(&img),
                    3 => image::imageops::rotate270(&img),
                    _ => img,
                };
                if img.width().max(img.height()) > MAX_TEXTURE {
                    return;
                }
                to_bgra(&mut img);
                if futures::executor::block_on(tx.send((img, delay))).is_err() {
                    return;
                }
                count += 1;
            }
            if count < 2 {
                return;
            }
        }
    });
    rx
}

type Frames = Box<dyn Iterator<Item = anyhow::Result<AnimationFrame>>>;

fn open_frames(path: &Path) -> anyhow::Result<Frames> {
    let mut head = [0u8; 12];
    let n = File::open(path)?.read(&mut head)?;
    if avif::is_avif(&head[..n]) {
        return Ok(Box::new(avif::frames(std::fs::read(path)?)?));
    }
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let format = reader.format();
    let file = reader.into_inner();
    let frames = match format {
        Some(image::ImageFormat::Gif) => GifDecoder::new(file)?.into_frames(),
        Some(image::ImageFormat::WebP) => WebPDecoder::new(file)?.into_frames(),
        Some(image::ImageFormat::Png) => PngDecoder::new(file)?.apng()?.into_frames(),
        _ => bail!("not an animation"),
    };
    Ok(Box::new(frames.map(|frame| {
        let frame = frame?;
        let delay = frame.delay().into();
        Ok((frame.into_buffer(), delay))
    })))
}

/// Что положить в буфер обмена: MIME и байты. Распространённые форматы — как есть, остальные
/// (AVIF, RAW, JPEG XL …) — в PNG, иначе вставить их почти никуда не получится.
pub fn clipboard(path: &Path) -> anyhow::Result<(&'static str, Vec<u8>)> {
    use image::ImageFormat::{Gif, Jpeg, Png, WebP};
    if is_svg(path) {
        return Ok(("image/svg+xml", std::fs::read(path)?));
    }
    let format = ImageReader::open(path)?.with_guessed_format()?.format();
    if let Some(format @ (Png | Jpeg | Gif | WebP)) = format {
        return Ok((format.to_mime_type(), std::fs::read(path)?));
    }
    let mut img = load(path, None, 0)?.pixels;
    to_bgra(&mut img); // обмен R и B обратим
    let mut out = Vec::new();
    img.write_with_encoder(PngEncoder::new_with_quality(
        &mut out,
        CompressionType::Fast,
        PngFilter::Adaptive,
    ))?;
    Ok(("image/png", out))
}

/// Вырезает плитку уровня `level` с рамкой в пиксель от соседей — без неё видны швы.
/// Возвращает пиксели и область оригинала (x, y, w, h), которую они покрывают.
pub fn tile(full: &RgbaImage, level: u32, tx: u32, ty: u32) -> (RgbaImage, [u32; 4]) {
    let side = crate::geometry::TILE << level;
    let border = 1 << level;
    let (w, h) = full.dimensions();
    let x0 = (tx * side).saturating_sub(border);
    let y0 = (ty * side).saturating_sub(border);
    let x1 = ((tx + 1) * side + border).min(w);
    let y1 = ((ty + 1) * side + border).min(h);
    let (cw, ch) = (x1 - x0, y1 - y0);
    let step = 1usize << level;
    let (ow, oh) = (cw.div_ceil(1 << level), ch.div_ceil(1 << level));
    let raw = full.as_raw();
    let stride = w as usize * 4;
    let mut out = Vec::with_capacity((ow * oh * 4) as usize);
    for oy in 0..oh as usize {
        let sy = y0 as usize + oy * step;
        if level == 0 {
            let start = sy * stride + x0 as usize * 4;
            out.extend_from_slice(&raw[start..start + cw as usize * 4]);
            continue;
        }
        let rows = step.min(y1 as usize - sy);
        for ox in 0..ow as usize {
            let sx = x0 as usize + ox * step;
            let cols = step.min(x1 as usize - sx);
            let mut sum = [0u32; 4];
            for y in sy..sy + rows {
                let start = y * stride + sx * 4;
                for px in raw[start..start + cols * 4].as_chunks::<4>().0 {
                    for (s, c) in sum.iter_mut().zip(px) {
                        *s += u32::from(*c);
                    }
                }
            }
            let n = (rows * cols) as u32;
            out.extend(sum.map(|s| (s / n) as u8));
        }
    }
    let img = RgbaImage::from_raw(ow, oh, out).expect("размер плитки посчитан выше");
    (img, [x0, y0, cw, ch])
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn sample(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 7, 255])
        })
    }

    #[test]
    fn preview_is_window_sized_and_keeps_the_full_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        sample(1200, 600).save(&path).unwrap();
        let p = load(&path, Some((300, 300)), 0).unwrap();
        assert_eq!((p.pixels.dimensions(), p.full), ((300, 150), (1200, 600)));
        assert!(!p.animated);
        let p = load(&path, Some((300, 300)), 1).unwrap();
        assert_eq!((p.pixels.dimensions(), p.full), ((150, 300), (600, 1200)));
        let p = load(&path, Some((5000, 5000)), 0).unwrap();
        assert_eq!(p.pixels.dimensions(), (1200, 600));
    }

    #[test]
    fn output_is_bgra() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        RgbaImage::from_pixel(2, 2, Rgba([255, 10, 0, 255]))
            .save(&path)
            .unwrap();
        let p = load(&path, None, 0).unwrap();
        assert_eq!(p.pixels.get_pixel(0, 0).0, [0, 10, 255, 255]);
    }

    #[test]
    fn broken_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "b.svg", "c.jxl"] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"\xff\x0anot an image").unwrap();
            assert!(load(&path, None, 0).is_err(), "{name}");
        }
        assert!(load(&dir.path().join("missing.png"), None, 0).is_err());
    }

    #[test]
    fn svg_is_drawn_at_window_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="#ff0000"/></svg>"##;
        std::fs::write(&path, svg).unwrap();
        let p = load(&path, Some((400, 400)), 0).unwrap();
        assert_eq!(p.pixels.dimensions(), (400, 200));
        assert_eq!(p.nominal, (20, 10));
        assert_eq!(p.pixels.get_pixel(200, 100).0, [0, 0, 255, 255]);
    }

    #[test]
    fn gif_frames_arrive_in_order_and_loop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.gif");
        let mut enc = image::codecs::gif::GifEncoder::new(File::create(&path).unwrap());
        for v in [0u8, 255] {
            let img = RgbaImage::from_pixel(4, 4, Rgba([v, v, v, 255]));
            enc.encode_frame(image::Frame::new(img)).unwrap();
        }
        drop(enc);
        assert!(load(&path, None, 0).unwrap().animated);
        let rx = animate(&path, 0);
        let seen: Vec<u8> = futures::executor::block_on_stream(rx)
            .take(4)
            .map(|(img, _)| img.get_pixel(0, 0).0[0])
            .collect();
        assert_eq!(seen, [0, 255, 0, 255]);
    }

    #[test]
    fn tiles_match_the_source() {
        let full = sample(1300, 700);
        let (t, area) = tile(&full, 0, 1, 0);
        assert_eq!(area, [511, 0, 514, 513]);
        assert_eq!(t.get_pixel(1, 5), full.get_pixel(512, 5));
        let (t, area) = tile(&full, 1, 1, 0);
        assert_eq!(area, [1022, 0, 278, 700]);
        assert_eq!(t.dimensions(), (139, 350));
    }

    fn testdata(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    /// Цвета четвертей (R, G, B, A) по порядку: верх-лево, верх-право, низ-лево, низ-право.
    fn quarters(l: &Loaded) -> [[u8; 4]; 4] {
        let (w, h) = l.pixels.dimensions();
        [(1, 1), (3, 1), (1, 3), (3, 3)].map(|(x, y)| {
            let [b, g, r, a] = l.pixels.get_pixel(w * x / 4, h * y / 4).0;
            [r, g, b, a].map(|v| {
                if v > 200 {
                    255
                } else if v < 55 {
                    0
                } else {
                    v
                }
            })
        })
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255; 4];

    #[test]
    fn avif_colors_and_bit_depths() {
        for name in [
            "q8.avif",
            "q10-444.avif",
            "q8-limited709.avif",
            "q-grid.avif",
        ] {
            let l = load(&testdata(name), None, 0).unwrap();
            assert_eq!(quarters(&l), [RED, GREEN, BLUE, WHITE], "{name}");
            assert!(!l.animated, "{name}");
        }
        let l = load(&testdata("q8.avif"), Some((32, 32)), 0).unwrap();
        assert_eq!((l.pixels.dimensions(), l.full), ((32, 16), (64, 32)));
    }

    #[test]
    fn avif_transforms_follow_the_container() {
        // irot=1: на 90° против часовой стрелки.
        let l = load(&testdata("q-irot.avif"), None, 0).unwrap();
        assert_eq!(l.full, (32, 64));
        assert_eq!(quarters(&l), [GREEN, WHITE, RED, BLUE]);
        // imir=1: слева направо.
        let l = load(&testdata("q-imir.avif"), None, 0).unwrap();
        assert_eq!(quarters(&l), [GREEN, RED, WHITE, BLUE]);
        let l = load(&testdata("q-both.avif"), None, 0).unwrap();
        assert_eq!(quarters(&l), [WHITE, GREEN, BLUE, RED]);
    }

    #[test]
    fn avif_alpha() {
        let l = load(&testdata("q-alpha.avif"), None, 0).unwrap();
        assert_eq!(quarters(&l).map(|q| q[3]), [255, 0, 255, 0]);
    }

    #[test]
    fn avif_animation_loops() {
        let path = testdata("anim.avif");
        assert!(load(&path, None, 0).unwrap().animated);
        let seen: Vec<bool> = futures::executor::block_on_stream(animate(&path, 0))
            .take(4)
            .map(|(img, _)| img.get_pixel(5, 5).0[0] > 128)
            .collect();
        assert_eq!(seen, [false, true, false, true]);
    }

    #[test]
    fn truncated_avif_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = std::fs::read(testdata("q8.avif")).unwrap();
        for len in [12, 40, bytes.len() / 2, bytes.len() - 20] {
            let path = dir.path().join("cut.avif");
            std::fs::write(&path, &bytes[..len]).unwrap();
            assert!(load(&path, None, 0).is_err(), "{len}");
        }
    }

    #[test]
    fn avif_is_copied_as_png() {
        let (mime, bytes) = clipboard(&testdata("q8.avif")).unwrap();
        assert_eq!(mime, "image/png");
        let img = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert!(img.get_pixel(5, 5).0[0] > 200, "красный остался красным");
    }

    /// Файлы с камер слишком велики для репозитория:
    /// `CONCHY_VIEW_RAW_DIR=папка cargo test --release raw_files -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn raw_files() {
        let dir = std::env::var("CONCHY_VIEW_RAW_DIR").unwrap();
        for path in crate::folder::list(Path::new(&dir)) {
            let time = std::time::Instant::now();
            let l = load(&path, Some((1920, 1080)), 0).unwrap();
            println!("{} {:?} {:?}", path.display(), l.full, time.elapsed());
            println!("  {:?}", crate::info::read(&path, None));
            let name = path.extension().unwrap().to_string_lossy().into_owned();
            let mut img = l.pixels;
            to_bgra(&mut img);
            img.save(std::env::temp_dir().join(format!("conchy-view-{name}.png")))
                .unwrap();
        }
    }
}
