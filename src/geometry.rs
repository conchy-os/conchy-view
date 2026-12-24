//! Положение картинки в окне. Всё в физических пикселях, без GPUI — удобно проверять тестами.

pub const MAX_SCALE: f32 = 32.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Zoom {
    /// Вписать в окно; маленькие картинки не растягиваются.
    Fit,
    /// Физических пикселей экрана на пиксель картинки.
    Scale(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub zoom: Zoom,
    /// Точка картинки в центре окна, в долях от её размера.
    pub center: (f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            zoom: Zoom::Fit,
            center: (0.5, 0.5),
        }
    }
}

pub fn fit_scale(image: (u32, u32), viewport: (f32, f32)) -> f32 {
    let (w, h) = (image.0.max(1) as f32, image.1.max(1) as f32);
    (viewport.0 / w).min(viewport.1 / h).clamp(1e-4, 1.0)
}

impl View {
    pub fn scale(&self, image: (u32, u32), viewport: (f32, f32)) -> f32 {
        match self.zoom {
            Zoom::Fit => fit_scale(image, viewport),
            Zoom::Scale(s) => s,
        }
    }

    pub fn rect(&self, image: (u32, u32), viewport: (f32, f32)) -> Rect {
        let scale = self.scale(image, viewport);
        let (w, h) = (image.0 as f32 * scale, image.1 as f32 * scale);
        Rect {
            x: viewport.0 / 2.0 - self.center.0 * w,
            y: viewport.1 / 2.0 - self.center.1 * h,
            w,
            h,
        }
    }

    /// Меняет масштаб так, чтобы точка под курсором осталась на месте.
    pub fn zoom_at(
        &mut self,
        scale: f32,
        anchor: (f32, f32),
        image: (u32, u32),
        viewport: (f32, f32),
    ) {
        let old = self.rect(image, viewport);
        let fit = fit_scale(image, viewport);
        let scale = scale.clamp(fit, MAX_SCALE);
        if scale <= fit * 1.001 {
            *self = Self::default();
            return;
        }
        let point = (
            (anchor.0 - old.x) / old.w.max(1e-3),
            (anchor.1 - old.y) / old.h.max(1e-3),
        );
        let (w, h) = (image.0 as f32 * scale, image.1 as f32 * scale);
        self.zoom = Zoom::Scale(scale);
        self.center = (
            point.0 + (viewport.0 / 2.0 - anchor.0) / w,
            point.1 + (viewport.1 / 2.0 - anchor.1) / h,
        );
        self.clamp(image, viewport);
    }

    pub fn pan(&mut self, dx: f32, dy: f32, image: (u32, u32), viewport: (f32, f32)) {
        let r = self.rect(image, viewport);
        self.center.0 -= dx / r.w.max(1.0);
        self.center.1 -= dy / r.h.max(1.0);
        self.clamp(image, viewport);
    }

    /// Не даёт утащить картинку за край; по оси, где она меньше окна, держит по центру.
    pub fn clamp(&mut self, image: (u32, u32), viewport: (f32, f32)) {
        let r = self.rect(image, viewport);
        let axis = |c: f32, size: f32, view: f32| {
            if size <= view {
                0.5
            } else {
                let half = view / 2.0 / size;
                c.clamp(half, 1.0 - half)
            }
        };
        self.center = (
            axis(self.center.0, r.w, viewport.0),
            axis(self.center.1, r.h, viewport.1),
        );
    }
}

/// Сторона плитки на экране, в пикселях текстуры.
pub const TILE: u32 = 512;

/// Уровень уменьшения (0 — оригинал, 1 — вдвое меньше …): текстура не мельче экрана.
pub fn mip_level(scale: f32) -> u32 {
    if scale >= 1.0 {
        0
    } else {
        (1.0 / scale).log2().floor().clamp(0.0, 8.0) as u32
    }
}

/// Диапазоны видимых плиток (x0..x1, y0..y1) на уровне `level`.
pub fn visible_tiles(
    image: (u32, u32),
    rect: Rect,
    viewport: (f32, f32),
    level: u32,
) -> (std::ops::Range<u32>, std::ops::Range<u32>) {
    let side = (TILE << level) as f32;
    let axis = |start: f32, size: f32, view: f32, pixels: u32| {
        let scale = size / pixels.max(1) as f32;
        let from = ((0.0 - start) / scale).clamp(0.0, pixels as f32);
        let to = ((view - start) / scale).clamp(0.0, pixels as f32);
        if to <= from {
            return 0..0;
        }
        (from / side).floor() as u32..(to / side).ceil() as u32
    };
    (
        axis(rect.x, rect.w, viewport.0, image.0),
        axis(rect.y, rect.h, viewport.1, image.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const VP: (f32, f32) = (1000.0, 500.0);

    #[test]
    fn fit_never_enlarges() {
        assert_eq!(fit_scale((100, 100), VP), 1.0);
        assert_eq!(fit_scale((2000, 500), VP), 0.5);
        let r = View::default().rect((2000, 500), VP);
        assert_eq!((r.x, r.y, r.w, r.h), (0.0, 125.0, 1000.0, 250.0));
    }

    #[test]
    fn zoom_keeps_the_point_under_the_cursor() {
        let image = (4000, 2000);
        let mut v = View::default();
        let anchor = (300.0, 200.0);
        let before = v.rect(image, VP);
        let p = (anchor.0 - before.x) / before.w;
        v.zoom_at(1.0, anchor, image, VP);
        let after = v.rect(image, VP);
        assert!(((anchor.0 - after.x) / after.w - p).abs() < 1e-3);
    }

    #[test]
    fn zooming_out_returns_to_fit() {
        let mut v = View::default();
        v.zoom_at(2.0, (1.0, 1.0), (4000, 2000), VP);
        v.zoom_at(0.0001, (900.0, 1.0), (4000, 2000), VP);
        assert_eq!(v, View::default());
    }

    #[test]
    fn pan_stops_at_the_edge() {
        let image = (4000, 2000);
        let mut v = View::default();
        v.zoom_at(1.0, (500.0, 250.0), image, VP);
        v.pan(1e6, 1e6, image, VP);
        let r = v.rect(image, VP);
        assert!(r.x.abs() < 0.1 && r.y.abs() < 0.1, "{r:?}");
    }

    #[test]
    fn tiles_cover_only_the_viewport() {
        let image = (20_000, 20_000);
        let mut v = View::default();
        v.zoom_at(1.0, (500.0, 250.0), image, VP);
        let (xs, ys) = visible_tiles(image, v.rect(image, VP), VP, mip_level(1.0));
        assert!(xs.len() <= 3 && ys.len() <= 2, "{xs:?} {ys:?}");
        assert_eq!(mip_level(0.3), 1);
        assert_eq!(mip_level(4.0), 0);
    }
}
