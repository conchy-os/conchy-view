//! Сведения о файле для боковой панели.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use exif::{In, Tag};

use crate::lang::{russian, tr};

pub type Row = (&'static str, String);

pub fn read(path: &Path, size: Option<(u32, u32)>) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(name) = path.file_name() {
        rows.push((tr("Name", "Имя"), name.to_string_lossy().into_owned()));
    }
    if let Some(dir) = path.parent() {
        rows.push((tr("Folder", "Папка"), dir.display().to_string()));
    }
    if let Some((w, h)) = size {
        rows.push((tr("Dimensions", "Размеры"), format!("{w} × {h}")));
    }
    if let Ok(meta) = path.metadata() {
        rows.push((tr("File size", "Размер файла"), human_size(meta.len())));
    }
    let Ok(file) = File::open(path) else {
        return rows;
    };
    let Ok(exif) = exif::Reader::new().read_from_container(&mut BufReader::new(file)) else {
        if crate::raw::is_raw(path) {
            rows.extend(raw_rows(path).unwrap_or_default());
        }
        return rows;
    };
    let text = |tag: Tag| {
        let field = exif.get_field(tag, In::PRIMARY)?;
        if let (Tag::ExposureTime, exif::Value::Rational(v)) = (tag, &field.value) {
            return v.first().map(|t| exposure_text(t.to_f64()));
        }
        let s = field.display_value().with_unit(&exif).to_string();
        let s = s.trim_matches(['"', ' ']).to_owned();
        (!s.is_empty()).then_some(s)
    };
    for (label, tag) in [
        (tr("Taken", "Снято"), Tag::DateTimeOriginal),
        (tr("Camera", "Камера"), Tag::Model),
        (tr("Lens", "Объектив"), Tag::LensModel),
        (tr("Aperture", "Диафрагма"), Tag::FNumber),
        (tr("Exposure", "Выдержка"), Tag::ExposureTime),
        ("ISO", Tag::PhotographicSensitivity),
        (tr("Focal length", "Фокусное"), Tag::FocalLength),
    ] {
        if let Some(value) = text(tag) {
            rows.push((label, value));
        }
    }
    rows
}

/// CR3 и RAF — не TIFF, общий читатель EXIF их не понимает.
fn raw_rows(path: &Path) -> anyhow::Result<Vec<Row>> {
    let meta = crate::raw::metadata(path)?;
    let exif = meta.exif;
    let lens = exif
        .lens_model
        .or(meta.lens.map(|l| l.lens_name))
        .filter(|l| !l.is_empty());
    let exposure = exif
        .exposure_time
        .filter(|t| t.n > 0)
        .map(|t| exposure_text(f64::from(t.n) / f64::from(t.d.max(1))));
    let ratio = |r: rawler::formats::tiff::Rational| f64::from(r.n) / f64::from(r.d.max(1));
    let iso = exif
        .iso_speed_ratings
        .map(u32::from)
        .or(exif.iso_speed)
        .or(exif.recommended_exposure_index);
    let values = [
        (tr("Taken", "Снято"), exif.date_time_original),
        (tr("Camera", "Камера"), Some(meta.model)),
        (tr("Lens", "Объектив"), lens),
        (
            tr("Aperture", "Диафрагма"),
            exif.fnumber.map(|f| format!("f/{:.1}", ratio(f))),
        ),
        (tr("Exposure", "Выдержка"), exposure),
        ("ISO", iso.map(|v| v.to_string())),
        (
            tr("Focal length", "Фокусное"),
            exif.focal_length.map(|f| format!("{:.0} mm", ratio(f))),
        ),
    ];
    Ok(values
        .into_iter()
        .filter_map(|(label, value)| Some((label, value?)))
        .collect())
}

fn exposure_text(seconds: f64) -> String {
    let unit = tr("s", "с");
    if seconds > 0.0 && seconds < 0.5 {
        format!("1/{:.0} {unit}", 1.0 / seconds)
    } else {
        format!("{seconds:.1} {unit}")
    }
}

fn human_size(bytes: u64) -> String {
    let units = if russian() {
        ["Б", "КБ", "МБ", "ГБ"]
    } else {
        ["B", "KB", "MB", "GB"]
    };
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", units[0])
    } else {
        format!("{value:.1} {}", units[unit])
    }
}
