//! AVIF: контейнер разбирает `zenavif-parse`, кадры AV1 — `rav1d` (порт dav1d на Rust).
//!
//! Обёртка над C-подобным API rav1d взята из просмотрщика reveal и переработана.
//! Copyright (c) 2026-PRESENT Konstantin Kireyev <https://github.com/knst0>, лицензия MIT,
//! полный текст — в файле THIRD_PARTY_NOTICES.md.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use image::RgbaImage;
use image::metadata::Orientation;
use moxcms::ColorProfile;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::Dav1dContext;
use rav1d::include::dav1d::headers::{
    DAV1D_MC_BT709, DAV1D_MC_BT2020_NCL, DAV1D_MC_IDENTITY, DAV1D_PIXEL_LAYOUT_I400,
    DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422, DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_unref, dav1d_data_wrap, dav1d_default_settings, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};
use rav1d::src::send_sync_non_null::SendSyncNonNull;
use zenavif_parse::{AvifParser, ColorInformation};

pub struct Avif {
    pub image: RgbaImage,
    pub profile: Option<ColorProfile>,
    pub orientation: Orientation,
    pub animated: bool,
}

pub fn is_avif(head: &[u8]) -> bool {
    head.len() >= 12 && &head[4..8] == b"ftyp" && matches!(&head[8..12], b"avif" | b"avis")
}

pub fn load(bytes: Vec<u8>, max_bytes: u64) -> anyhow::Result<Avif> {
    let parser = AvifParser::from_owned(bytes)?;
    if let Some(size) = parser.spatial_extents() {
        let need = u64::from(size.width) * u64::from(size.height) * 4;
        ensure!(need <= max_bytes, "image is too large");
    }
    let animated = parser.animation_info().is_some_and(|a| a.frame_count > 1);
    let premultiplied = parser.premultiplied_alpha();
    let image = match parser.grid_config() {
        Some(grid) if parser.grid_tile_count() > 0 => {
            let (columns, rows) = (u32::from(grid.columns), u32::from(grid.rows));
            let size = (grid.output_width, grid.output_height);
            load_grid(&parser, columns, rows, size)?
        }
        _ => {
            let color = parser.primary_data()?;
            let alpha = parser.alpha_data().transpose()?;
            Decoders::new()?.frame(&color, alpha.as_deref(), premultiplied)?
        }
    };
    let profile = match parser.color_info() {
        Some(ColorInformation::IccProfile(icc)) => ColorProfile::new_from_slice(icc).ok(),
        // 12 — Display P3: так снимают телефоны.
        Some(ColorInformation::Nclx {
            color_primaries: 12,
            ..
        }) => Some(ColorProfile::new_display_p3()),
        _ => None,
    };
    let orientation = orientation(
        parser.rotation().map_or(0, |r| r.angle),
        parser.mirror().map(|m| m.axis),
    );
    Ok(Avif {
        image,
        profile,
        orientation,
        animated,
    })
}

/// Большие фото хранятся сеткой плиток. Прозрачность у сеток парсер не отдаёт — рисуем без неё.
fn load_grid(
    parser: &AvifParser<'_>,
    columns: u32,
    rows: u32,
    (width, height): (u32, u32),
) -> anyhow::Result<RgbaImage> {
    let count = (columns * rows) as usize;
    ensure!(
        count > 0 && parser.grid_tile_count() >= count,
        "avif grid is missing tiles"
    );
    let mut decoders = Decoders::new()?;
    let mut out: Option<RgbaImage> = None;
    for index in 0..count {
        let color = parser.tile_data(index)?;
        let tile = decoders.frame(&color, None, false)?;
        let (tw, th) = tile.dimensions();
        let out = out.get_or_insert_with(|| {
            let side = |wanted: u32, full: u32| if wanted == 0 { full } else { wanted.min(full) };
            RgbaImage::new(side(width, tw * columns), side(height, th * rows))
        });
        let (column, row) = (index as u32 % columns, index as u32 / columns);
        image::imageops::replace(out, &tile, (column * tw).into(), (row * th).into());
    }
    out.context("empty avif grid")
}

/// `irot` считает против часовой стрелки, `imir` применяется после него.
fn orientation(angle: u16, mirror: Option<u8>) -> Orientation {
    // Повороты по часовой стрелке, затем отражение: 0 — сверху вниз, 1 — слева направо.
    match (angle % 360, mirror) {
        (0, None) => Orientation::NoTransforms,
        (90, None) => Orientation::Rotate270,
        (180, None) => Orientation::Rotate180,
        (270, None) => Orientation::Rotate90,
        (0, Some(0)) | (180, Some(1)) => Orientation::FlipVertical,
        (0, Some(1)) | (180, Some(0)) => Orientation::FlipHorizontal,
        // Поворот на 270° и отражение слева направо равны повороту на 90° с отражением сверху вниз.
        (270, Some(1)) | (90, Some(0)) => Orientation::Rotate90FlipH,
        (270, Some(0)) | (90, Some(1)) => Orientation::Rotate270FlipH,
        _ => Orientation::NoTransforms,
    }
}

/// Кадры анимированного AVIF по одному.
pub struct Frames {
    parser: AvifParser<'static>,
    decoders: Decoders,
    index: usize,
    count: usize,
}

pub fn frames(bytes: Vec<u8>) -> anyhow::Result<Frames> {
    let parser = AvifParser::from_owned(bytes)?;
    let count = parser.animation_info().map_or(0, |a| a.frame_count);
    Ok(Frames {
        parser,
        decoders: Decoders::new()?,
        index: 0,
        count,
    })
}

impl Iterator for Frames {
    type Item = anyhow::Result<(RgbaImage, Duration)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.count {
            return None;
        }
        let premultiplied = self.parser.animation_premultiplied_alpha() == Some(true);
        let result = (|| {
            let frame = self.parser.frame(self.index)?;
            let alpha = frame.alpha_data.as_deref();
            let image = self.decoders.frame(&frame.data, alpha, premultiplied)?;
            Ok((image, Duration::from_millis(frame.duration_ms.into())))
        })();
        self.index += 1;
        Some(result)
    }
}

/// Цвет и прозрачность — два отдельных потока AV1.
struct Decoders {
    color: Decoder,
    alpha: Option<Decoder>,
}

impl Decoders {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            color: Decoder::new()?,
            alpha: None,
        })
    }

    fn frame(
        &mut self,
        color: &[u8],
        alpha: Option<&[u8]>,
        premultiplied: bool,
    ) -> anyhow::Result<RgbaImage> {
        let mut image = self.color.decode(color)?.to_rgba()?;
        if let Some(data) = alpha {
            let decoder = match &mut self.alpha {
                Some(decoder) => decoder,
                None => self.alpha.insert(Decoder::new()?),
            };
            let alpha = decoder.decode(data)?;
            if (alpha.width, alpha.height) == (image.width() as usize, image.height() as usize) {
                alpha.write_alpha(&mut image, premultiplied);
            }
        }
        Ok(image)
    }
}

struct Decoder(Option<Dav1dContext>);

impl Decoder {
    fn new() -> anyhow::Result<Self> {
        let mut settings = std::mem::MaybeUninit::uninit();
        // SAFETY: функция полностью заполняет структуру по переданному указателю.
        let mut settings = unsafe {
            dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).context("null")?);
            settings.assume_init()
        };
        settings.n_threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8) as _;
        // Отдавать кадр сразу, а не копить очередь.
        settings.max_frame_delay = 1;
        let mut context = None;
        // SAFETY: оба указателя смотрят на живые локальные переменные.
        let code = unsafe { dav1d_open(NonNull::new(&mut context), NonNull::new(&mut settings)) };
        ensure!(code.0 == 0 && context.is_some(), "av1 decoder: {}", code.0);
        Ok(Self(context))
    }

    /// Декодирует один кадр. Если в данных их несколько (слои), нужен последний.
    fn decode(&mut self, payload: &[u8]) -> anyhow::Result<Picture> {
        ensure!(!payload.is_empty(), "empty av1 data");
        let context = self.0.context("av1 decoder is closed")?;
        let mut data = Data::new(payload)?;
        let mut picture = None;
        loop {
            while data.0.sz > 0 {
                // SAFETY: контекст открыт, `data` жива до конца функции.
                let code = unsafe { dav1d_send_data(Some(context), NonNull::new(&mut data.0)) };
                match code.0 {
                    0 => {}
                    AGAIN => break,
                    code => bail!("av1 data rejected: {code}"),
                }
            }
            match next_picture(context)? {
                Some(next) => picture = Some(next),
                None if data.0.sz == 0 => break,
                None => bail!("av1 decoder is stuck"),
            }
        }
        picture.context("no av1 picture")
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: контекст получен от dav1d_open и закрывается один раз.
        unsafe { dav1d_close(NonNull::new(&mut self.0)) };
    }
}

/// -EAGAIN: декодеру нужны ещё данные или место.
const AGAIN: i32 = -11;

struct Data(Dav1dData);

impl Data {
    fn new(payload: &[u8]) -> anyhow::Result<Self> {
        unsafe extern "C" fn free(_: *const u8, cookie: Option<SendSyncNonNull<c_void>>) {
            if let Some(cookie) = cookie {
                // SAFETY: `cookie` — Box<Vec<u8>>, отданный ниже через Box::into_raw.
                drop(unsafe { Box::from_raw(cookie.as_ptr().as_ptr().cast::<Vec<u8>>()) });
            }
        }
        let mut owned = Box::new(payload.to_vec());
        let (pointer, len) = (owned.as_mut_ptr(), owned.len());
        let cookie = Box::into_raw(owned);
        let mut data = Dav1dData::default();
        // SAFETY: буфер живёт в куче, пока rav1d не вызовет `free` с тем же `cookie`.
        let code = unsafe {
            dav1d_data_wrap(
                NonNull::new(&mut data),
                NonNull::new(pointer),
                len,
                Some(free),
                NonNull::new(cookie.cast::<c_void>()).map(|c| SendSyncNonNull::new_unchecked(c)),
            )
        };
        if code.0 != 0 {
            // SAFETY: при ошибке rav1d буфер не забрал.
            drop(unsafe { Box::from_raw(cookie) });
            bail!("av1 buffer: {}", code.0);
        }
        Ok(Self(data))
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: структура заполнена dav1d_data_wrap; пустая тоже допустима.
        unsafe { dav1d_data_unref(NonNull::new(&mut self.0)) };
    }
}

struct RawPicture(Dav1dPicture);

impl Drop for RawPicture {
    fn drop(&mut self) {
        // SAFETY: картинка получена от dav1d_get_picture и освобождается один раз.
        unsafe { dav1d_picture_unref(NonNull::new(&mut self.0)) };
    }
}

fn next_picture(context: Dav1dContext) -> anyhow::Result<Option<Picture>> {
    let mut raw = Dav1dPicture::default();
    // SAFETY: контекст открыт, `raw` — живая локальная переменная.
    let code = unsafe { dav1d_get_picture(Some(context), NonNull::new(&mut raw)) };
    match code.0 {
        0 => Picture::copy(&RawPicture(raw).0).map(Some),
        AGAIN => Ok(None),
        code => bail!("av1 decoding failed: {code}"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
    /// Плоскости уже G, B, R.
    Identity,
}

/// Копия картинки, приведённая к 8 битам.
struct Picture {
    width: usize,
    height: usize,
    /// Одна плоскость (серая) или три.
    planes: Vec<Vec<u8>>,
    /// Сдвиги размеров цветовых плоскостей по x и y.
    shift: (u32, u32),
    full_range: bool,
    matrix: Matrix,
}

impl Picture {
    fn copy(raw: &Dav1dPicture) -> anyhow::Result<Self> {
        let (width, height) = (usize::try_from(raw.p.w)?, usize::try_from(raw.p.h)?);
        let depth = u32::try_from(raw.p.bpc)?;
        ensure!(width > 0 && height > 0, "empty av1 picture");
        ensure!(matches!(depth, 8 | 10 | 12), "unsupported av1 bit depth");
        let (count, shift) = match raw.p.layout {
            DAV1D_PIXEL_LAYOUT_I400 => (1, (0, 0)),
            DAV1D_PIXEL_LAYOUT_I420 => (3, (1, 1)),
            DAV1D_PIXEL_LAYOUT_I422 => (3, (1, 0)),
            DAV1D_PIXEL_LAYOUT_I444 => (3, (0, 0)),
            _ => bail!("unsupported av1 layout"),
        };
        let mut planes = Vec::with_capacity(count);
        for index in 0..count {
            let base = raw.data[index].context("missing av1 plane")?;
            let base = base.as_ptr().cast::<u8>().cast_const();
            let (w, h, stride) = if index == 0 {
                (width, height, raw.stride[0])
            } else {
                let (sx, sy) = shift;
                let w = width.div_ceil(1 << sx);
                (w, height.div_ceil(1 << sy), raw.stride[1])
            };
            let mut plane = Vec::with_capacity(w * h);
            for y in 0..h {
                // SAFETY: rav1d гарантирует h строк по w отсчётов с шагом `stride` байт;
                // при глубине больше 8 бит отсчёт занимает два выровненных байта.
                unsafe {
                    let row = base.offset(stride * y as isize);
                    if depth == 8 {
                        plane.extend_from_slice(std::slice::from_raw_parts(row, w));
                    } else {
                        let row = std::slice::from_raw_parts(row.cast::<u16>(), w);
                        plane.extend(row.iter().map(|v| (v >> (depth - 8)).min(255) as u8));
                    }
                }
            }
            planes.push(plane);
        }
        let (mut full_range, mut matrix) = (false, Matrix::Bt601);
        if let Some(header) = raw.seq_hdr {
            // SAFETY: заголовок живёт, пока жива картинка.
            let header = unsafe { header.as_ref() };
            full_range = header.color_range != 0;
            matrix = match header.mtrx {
                DAV1D_MC_BT709 => Matrix::Bt709,
                DAV1D_MC_BT2020_NCL => Matrix::Bt2020,
                DAV1D_MC_IDENTITY if count == 3 => Matrix::Identity,
                _ => Matrix::Bt601,
            };
        }
        Ok(Self {
            width,
            height,
            planes,
            shift,
            full_range,
            matrix,
        })
    }

    fn luma(&self, value: u8) -> f32 {
        if self.full_range {
            f32::from(value)
        } else {
            (f32::from(value) - 16.0) * (255.0 / 219.0)
        }
    }

    fn to_rgba(&self) -> anyhow::Result<RgbaImage> {
        let mut out = vec![255u8; self.width * self.height * 4];
        let (kr, kb) = match self.matrix {
            Matrix::Bt709 => (0.2126f32, 0.0722f32),
            Matrix::Bt2020 => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
        let kg = 1.0 - kr - kb;
        let chroma = if self.full_range { 1.0 } else { 255.0 / 224.0 };
        let (rv, bu) = (2.0 * (1.0 - kr) * chroma, 2.0 * (1.0 - kb) * chroma);
        let (gv, gu) = (rv * kr / kg, bu * kb / kg);
        let (sx, sy) = self.shift;
        let chroma_width = self.width.div_ceil(1 << sx);
        let rows = out.chunks_exact_mut(self.width * 4);
        for (y, (line, luma)) in rows
            .zip(self.planes[0].chunks_exact(self.width))
            .enumerate()
        {
            let pixels = line.as_chunks_mut::<4>().0.iter_mut().zip(luma);
            if self.planes.len() < 3 {
                for (px, l) in pixels {
                    px[..3].fill(self.luma(*l) as u8);
                }
                continue;
            }
            let start = (y >> sy) * chroma_width;
            let us = &self.planes[1][start..start + chroma_width];
            let vs = &self.planes[2][start..start + chroma_width];
            for (x, (px, l)) in pixels.enumerate() {
                let (u, v) = (us[x >> sx], vs[x >> sx]);
                if self.matrix == Matrix::Identity {
                    px[..3].copy_from_slice(&[v, *l, u]);
                    continue;
                }
                // `as u8` сам обрезает до 0..=255; 0.5 — округление.
                let l = self.luma(*l) + 0.5;
                let (u, v) = (f32::from(u) - 128.0, f32::from(v) - 128.0);
                px[0] = (l + rv * v) as u8;
                px[1] = (l - gv * v - gu * u) as u8;
                px[2] = (l + bu * u) as u8;
            }
        }
        RgbaImage::from_raw(self.width as u32, self.height as u32, out).context("avif buffer")
    }

    fn write_alpha(&self, image: &mut RgbaImage, premultiplied: bool) {
        for (px, a) in image.as_chunks_mut::<4>().0.iter_mut().zip(&self.planes[0]) {
            let a = (self.luma(*a) + 0.5) as u8;
            px[3] = a;
            if premultiplied && a != 0 && a != 255 {
                for c in &mut px[..3] {
                    *c = (u32::from(*c) * 255 / u32::from(a)).min(255) as u8;
                }
            }
        }
    }
}
