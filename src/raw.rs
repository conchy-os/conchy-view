//! Снимки RAW с фотокамер.
//!
//! Камера кладёт в файл готовый JPEG: он открывается быстро и выглядит как на её экране.
//! Сам RAW проявляем, только если JPEG нет или он слишком мал: это в разы дольше,
//! а цвета заметно отличаются от задуманных камерой.

use std::path::Path;

use anyhow::Context as _;
use image::DynamicImage;
use image::metadata::Orientation;
use rawler::decoders::{Decoder, RawDecodeParams, RawMetadata};
use rawler::imgop::develop::RawDevelop;
use rawler::rawsource::RawSource;

pub const EXTENSIONS: &[&str] = &[
    "3fr", "arw", "cr2", "cr3", "crw", "dcr", "dng", "erf", "iiq", "kdc", "mos", "mrw", "nef",
    "nrw", "orf", "pef", "raf", "rw2", "sr2", "srf", "srw",
];

pub fn is_raw(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

fn open(path: &Path) -> anyhow::Result<(RawSource, Box<dyn Decoder>)> {
    let source = RawSource::new(path)?;
    let decoder = rawler::get_decoder(&source)?;
    Ok((source, decoder))
}

pub struct Raw {
    pub image: DynamicImage,
    pub orientation: Orientation,
    /// Размер полного снимка до поворота: `image` бывает меньше.
    pub full: (u32, u32),
}

pub fn load(path: &Path) -> anyhow::Result<Raw> {
    // Незнакомая камера (новее библиотеки) или повреждённый RAW: достаём JPEG сами.
    decode(path).or_else(|err| {
        let (image, orientation) = embedded_jpeg(path).ok_or(err)?;
        Ok(Raw::whole(image, orientation))
    })
}

impl Raw {
    fn whole(image: DynamicImage, orientation: Orientation) -> Self {
        let full = (image.width(), image.height());
        Self {
            image,
            orientation,
            full,
        }
    }
}

/// Годится ли JPEG вместо снимка `full`: достаточно подробный и не обрезан до других пропорций.
fn stands_for(jpeg: (u32, u32), full: (u32, u32)) -> bool {
    let aspect = |(w, h): (u32, u32)| w as f32 / h.max(1) as f32;
    jpeg.0 * 2 >= full.0 && (aspect(jpeg) / aspect(full) - 1.0).abs() < 0.01
}

/// Самый большой JPEG внутри файла, где бы он ни лежал.
fn embedded_jpeg(path: &Path) -> Option<(DynamicImage, Orientation)> {
    let bytes = std::fs::read(path).ok()?;
    let reader = |start: usize| {
        let data = std::io::Cursor::new(&bytes[start..]);
        image::ImageReader::with_format(data, image::ImageFormat::Jpeg)
    };
    let mut found: Vec<(u64, usize)> = bytes
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == [0xff, 0xd8, 0xff])
        .filter_map(|(start, _)| {
            let (w, h) = reader(start).into_dimensions().ok()?;
            Some((u64::from(w) * u64::from(h), start))
        })
        .collect();
    // Матрица бывает сжата JPEG без потерь: такой блок не прочитается, берём следующий.
    found.sort_unstable_by(|a, b| b.cmp(a));
    let image = found.iter().find_map(|(_, s)| reader(*s).decode().ok())?;
    let orientation = exif::Reader::new()
        .read_from_container(&mut std::io::Cursor::new(&bytes))
        .ok()
        .and_then(|e| {
            e.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?
                .value
                .get_uint(0)
        })
        .and_then(|o| Orientation::from_exif(o as u8))
        .unwrap_or(Orientation::NoTransforms);
    Some((image, orientation))
}

fn decode(path: &Path) -> anyhow::Result<Raw> {
    let (source, decoder) = open(path)?;
    let params = RawDecodeParams::default();
    let orientation = decoder
        .raw_metadata(&source, &params)
        .ok()
        .and_then(|m| m.exif.orientation)
        .and_then(|o| Orientation::from_exif(o as u8))
        .unwrap_or(Orientation::NoTransforms);

    // `dummy`: только размеры, без распаковки матрицы.
    let sensor = decoder.raw_image(&source, &params, true)?;
    let full = sensor
        .crop_area
        .or(sensor.active_area)
        .map_or((sensor.width, sensor.height), |a| (a.d.w, a.d.h));
    let full = (full.0 as u32, full.1 as u32);
    for embedded in [
        decoder.full_image(&source, &params),
        decoder.preview_image(&source, &params),
    ] {
        let Ok(Some(image)) = embedded else { continue };
        let size = (image.width(), image.height());
        if size.0.max(size.1) as f32 >= full.0 as f32 * 0.9 {
            return Ok(Raw::whole(image, orientation));
        }
        if stands_for(size, full) {
            return Ok(Raw {
                image,
                orientation,
                full,
            });
        }
    }
    let raw = decoder.raw_image(&source, &params, false)?;
    let image = RawDevelop::default()
        .develop_intermediate(&raw)?
        .to_dynamic_image()
        .context("raw development failed")?;
    Ok(Raw::whole(image, orientation))
}

pub fn metadata(path: &Path) -> anyhow::Result<RawMetadata> {
    let (source, decoder) = open(path)?;
    Ok(decoder.raw_metadata(&source, &RawDecodeParams::default())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_camera_falls_back_to_the_largest_embedded_jpeg() {
        let jpeg = |w, h| {
            let mut out = std::io::Cursor::new(Vec::new());
            DynamicImage::new_rgb8(w, h)
                .write_to(&mut out, image::ImageFormat::Jpeg)
                .unwrap();
            out.into_inner()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.arw");
        let bytes = [
            b"II*\0junk".to_vec(),
            jpeg(16, 8),
            jpeg(64, 48),
            vec![7; 99],
        ]
        .concat();
        std::fs::write(&path, bytes).unwrap();
        let raw = load(&path).unwrap();
        assert_eq!((raw.image.width(), raw.image.height()), (64, 48));
        assert_eq!(raw.full, (64, 48));

        std::fs::write(&path, b"II*\0nothing here").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn small_or_cropped_jpeg_does_not_stand_for_the_photo() {
        let full = (6240, 4160);
        assert!(stands_for((4416, 2944), full));
        assert!(!stands_for((1620, 1080), full), "слишком мал");
        assert!(!stands_for((4416, 2484), full), "другие пропорции");
    }
}
