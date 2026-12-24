//! Окно просмотрщика.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use futures::StreamExt as _;
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, Corners, CursorStyle, ExternalPaths, FocusHandle,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, PathPromptOptions,
    PinchEvent, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, Task,
    Window, canvas, div, point, prelude::*, px, size,
};
use image::{Frame, RgbaImage};
use ui::patterns::surface::{PanelSurface as _, surface_padding};
use ui::{
    ActiveTheme as _, ButtonCommon as _, Clickable as _, Color, Disableable as _, Divider,
    ElevationIndex, Icon, IconButton, IconName, IconSize, Label, LabelCommon as _, Spacing,
    TextSize, Toggleable as _, Tooltip, h_flex, v_flex,
};

use crate::geometry::{Rect, View, Zoom, mip_level, visible_tiles};
use crate::lang::tr;
use crate::{decode, folder, info};

const CONTROLS_TIMEOUT: Duration = Duration::from_millis(2500);
const TOAST_TIMEOUT: Duration = Duration::from_millis(2500);
const ZOOM_STEP: f32 = 1.25;
/// На строку прокрутки; щелчок колеса — обычно три строки, то есть около 1.25.
const WHEEL_STEP: f32 = 1.077;
/// Плиток за кадр: остальные доедут следующими кадрами, под ними пока видна уменьшенная копия.
const TILES_PER_FRAME: usize = 8;
/// Столько лишних плиток держим за краем экрана, чтобы сдвиг туда-обратно был мгновенным.
const SPARE_TILES: usize = 24;

struct Preview {
    image: Arc<RenderImage>,
    size: (u32, u32),
    full: (u32, u32),
    nominal: (u32, u32),
    animated: bool,
    /// Для какого окна уменьшено.
    target: (u32, u32),
}

type PreviewResult = Result<Arc<Preview>, SharedString>;
type TileKey = (u32, u32, u32);

struct Tile {
    image: Arc<RenderImage>,
    /// Область оригинала: x, y, w, h.
    area: [u32; 4],
}

/// Один прямоугольник для отрисовки: видимая часть, вся картинка, текстура.
type Quad = (Bounds<Pixels>, Bounds<Pixels>, Arc<RenderImage>);

pub struct Viewer {
    focus: FocusHandle,
    files: Vec<PathBuf>,
    index: usize,
    /// Четверти оборота текущего фото.
    turns: u8,
    view: View,
    /// Физический размер окна; `None` до первой отрисовки.
    viewport: Option<(u32, u32)>,

    previews: HashMap<PathBuf, PreviewResult>,
    loading: HashMap<PathBuf, Task<()>>,
    /// Оригинал: живёт, только пока фото приближено.
    full: Option<Arc<RgbaImage>>,
    full_task: Option<Task<()>>,
    tiles: HashMap<TileKey, Tile>,
    frame: Option<Arc<RenderImage>>,
    animation: Option<Task<()>>,
    /// Последняя показанная картинка и размер её оригинала: остаётся на экране,
    /// пока читается следующее фото, чтобы окно не мигало пустотой.
    shown: Option<(Arc<RenderImage>, (u32, u32))>,
    /// Текстуры, которые пора убрать из видеопамяти.
    garbage: Vec<Arc<RenderImage>>,

    drag: Option<Point<Pixels>>,
    controls: bool,
    controls_hovered: bool,
    controls_task: Option<Task<()>>,
    show_info: bool,
    info: Vec<info::Row>,
    info_task: Option<Task<()>>,
    toast: Option<SharedString>,
    toast_task: Option<Task<()>>,
    list_task: Option<Task<()>>,
    title: String,
}

fn texture(pixels: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(vec![Frame::new(pixels)]))
}

impl Viewer {
    pub fn new(paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self {
            focus,
            files: Vec::new(),
            index: 0,
            turns: 0,
            view: View::default(),
            viewport: None,
            previews: HashMap::new(),
            loading: HashMap::new(),
            full: None,
            full_task: None,
            tiles: HashMap::new(),
            frame: None,
            animation: None,
            shown: None,
            garbage: Vec::new(),
            drag: None,
            controls: true,
            controls_hovered: false,
            controls_task: None,
            show_info: false,
            info: Vec::new(),
            info_task: None,
            toast: None,
            toast_task: None,
            list_task: None,
            title: String::new(),
        };
        this.open_all(paths, cx);
        this.wake_controls(cx);
        this
    }

    // -- файлы ---------------------------------------------------------------

    /// Один файл открывается вместе со своей папкой; несколько — листаются только они.
    fn open_all(&mut self, mut paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.len() > 1 {
            // Из выделения с посторонними файлами берём картинки.
            let images = paths.iter().filter(|p| folder::is_image(p)).cloned();
            let images: Vec<_> = images.collect();
            if images.len() > 1 {
                self.list_task = None;
                self.files = images;
                self.index = 0;
                self.forget_previews();
                self.changed(cx);
                return;
            }
            if !images.is_empty() {
                paths = images;
            }
        }
        if let Some(path) = paths.into_iter().next() {
            self.open(path, cx);
        }
    }

    /// Показывает файл сразу, а список соседей читает в фоне: большая папка не задерживает фото.
    fn open(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let is_dir = path.is_dir();
        let dir = if is_dir {
            path.clone()
        } else {
            path.parent().unwrap_or(Path::new("/")).to_owned()
        };
        self.files = if is_dir { vec![] } else { vec![path.clone()] };
        self.index = 0;
        self.forget_previews();
        self.changed(cx);
        let list = cx.background_spawn(async move { folder::list(&dir) });
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let files = list.await;
            let _ = this.update(cx, |this, cx| {
                let current = this.files.get(this.index).cloned();
                match current {
                    Some(current) => {
                        // Файл с непривычным расширением в список не попал — показываем его одного.
                        if let Some(i) = files.iter().position(|f| *f == current) {
                            this.files = files;
                            this.index = i;
                            this.load_around(cx);
                        }
                    }
                    None if files.is_empty() => {
                        this.toast(tr("No images here", "Здесь нет изображений"), cx)
                    }
                    None => {
                        this.files = files;
                        this.changed(cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn current(&self) -> Option<&PathBuf> {
        self.files.get(self.index)
    }

    fn preview(&self) -> Option<&Arc<Preview>> {
        self.previews.get(self.current()?)?.as_ref().ok()
    }

    fn go(&mut self, index: usize, cx: &mut Context<Self>) {
        if index != self.index && index < self.files.len() {
            self.index = index;
            self.changed(cx);
        }
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let len = self.files.len();
        if len > 1 {
            let next = if forward {
                self.index + 1
            } else {
                self.index + len - 1
            };
            self.go(next % len, cx);
        }
    }

    /// Текущее фото сменилось: сбрасываем всё, что относилось к прежнему.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.turns = 0;
        self.reset_view();
        self.load_around(cx);
        self.start_animation(cx);
        self.load_info(cx);
        cx.notify();
    }

    fn reset_view(&mut self) {
        self.view = View::default();
        self.drop_full();
        self.animation = None;
        self.garbage.extend(self.frame.take());
    }

    fn drop_full(&mut self) {
        self.full = None;
        self.full_task = None;
        self.garbage
            .extend(self.tiles.drain().map(|(_, t)| t.image));
    }

    fn forget_previews(&mut self) {
        self.loading.clear();
        let old = self.previews.drain().filter_map(|(_, p)| p.ok());
        self.garbage.extend(old.map(|p| p.image.clone()));
    }

    /// Держит в памяти текущее фото и двух соседей, остальное выгружает.
    fn load_around(&mut self, cx: &mut Context<Self>) {
        let (Some(target), Some(current)) = (self.viewport, self.current().cloned()) else {
            return;
        };
        let len = self.files.len();
        let neighbours = [
            self.files[(self.index + 1) % len].clone(),
            self.files[(self.index + len - 1) % len].clone(),
        ];
        let keep = |p: &PathBuf| *p == current || neighbours.contains(p);
        self.loading.retain(|p, _| keep(p));
        let garbage = &mut self.garbage;
        self.previews.retain(|p, preview| {
            let kept = keep(p);
            if let (false, Ok(preview)) = (kept, preview) {
                garbage.push(preview.image.clone());
            }
            kept
        });

        self.load_preview(current.clone(), target, self.turns, cx);
        // Соседи — после текущего, чтобы не отнимать у него процессор.
        if matches!(self.previews.get(&current), Some(Ok(p)) if p.target == target)
            || matches!(self.previews.get(&current), Some(Err(_)))
        {
            for path in neighbours {
                if path != current {
                    self.load_preview(path, target, 0, cx);
                }
            }
        }
    }

    fn load_preview(
        &mut self,
        path: PathBuf,
        target: (u32, u32),
        turns: u8,
        cx: &mut Context<Self>,
    ) {
        let ready = match self.previews.get(&path) {
            // Окно выросло, а картинка была уменьшена — нужна копия покрупнее.
            Some(Ok(p)) => p.target == target || p.size == p.full,
            Some(Err(_)) => true,
            None => false,
        };
        if ready || self.loading.contains_key(&path) {
            if let Some(Ok(p)) = self.previews.get_mut(&path)
                && p.target != target
                && let Some(p) = Arc::get_mut(p)
            {
                p.target = target;
            }
            return;
        }
        let job = cx.background_spawn({
            let path = path.clone();
            async move { decode::load(&path, Some(target), turns) }
        });
        let task = cx.spawn({
            let path = path.clone();
            async move |this, cx| {
                let result = job.await;
                let _ = this.update(cx, |this, cx| {
                    this.loading.remove(&path);
                    let result = result
                        .map(|l| {
                            Arc::new(Preview {
                                size: l.pixels.dimensions(),
                                image: texture(l.pixels),
                                full: l.full,
                                nominal: l.nominal,
                                animated: l.animated,
                                target,
                            })
                        })
                        .map_err(|e| SharedString::from(e.to_string()));
                    if let Some(Ok(old)) = this.previews.insert(path.clone(), result) {
                        this.garbage.push(old.image.clone());
                    }
                    if this.current() == Some(&path) {
                        this.start_animation(cx);
                        this.load_info(cx);
                    }
                    // Окно могло измениться, пока мы читали.
                    this.load_around(cx);
                    cx.notify();
                });
            }
        });
        self.loading.insert(path, task);
    }

    fn load_full(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.current().cloned() else {
            return;
        };
        if self.full.is_some() || self.full_task.is_some() {
            return;
        }
        let turns = self.turns;
        let job = cx.background_spawn(async move { decode::load(&path, None, turns) });
        self.full_task = Some(cx.spawn(async move |this, cx| {
            // При ошибке остаётся уменьшенная копия; задача не сбрасывается, чтобы не повторять.
            if let Ok(loaded) = job.await {
                let _ = this.update(cx, |this, cx| {
                    this.full = Some(Arc::new(loaded.pixels));
                    cx.notify();
                });
            }
        }));
    }

    fn start_animation(&mut self, cx: &mut Context<Self>) {
        if self.animation.is_some() || !self.preview().is_some_and(|p| p.animated) {
            return;
        }
        let Some(path) = self.current() else { return };
        let mut frames = decode::animate(path, self.turns);
        self.animation = Some(cx.spawn(async move |this, cx| {
            while let Some((pixels, delay)) = frames.next().await {
                let shown = this.update(cx, |this, cx| {
                    let old = this.frame.replace(texture(pixels));
                    this.garbage.extend(old);
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
                cx.background_executor().timer(delay).await;
            }
        }));
    }

    fn load_info(&mut self, cx: &mut Context<Self>) {
        self.info_task = None;
        let Some(path) = self.current().cloned().filter(|_| self.show_info) else {
            return;
        };
        let size = self.preview().map(|p| p.nominal);
        let job = cx.background_spawn(async move { info::read(&path, size) });
        self.info_task = Some(cx.spawn(async move |this, cx| {
            let rows = job.await;
            let _ = this.update(cx, |this, cx| {
                this.info = rows;
                cx.notify();
            });
        }));
    }

    // -- действия ------------------------------------------------------------

    fn rotate(&mut self, clockwise: bool, cx: &mut Context<Self>) {
        let Some(path) = self.current().cloned() else {
            return;
        };
        self.turns = (self.turns + if clockwise { 1 } else { 3 }) % 4;
        self.reset_view();
        self.loading.remove(&path);
        if let Some(Ok(old)) = self.previews.remove(&path) {
            self.garbage.push(old.image.clone());
        }
        self.load_around(cx);
        cx.notify();
    }

    fn geometry(&self) -> Option<((u32, u32), (f32, f32))> {
        let vp = self.viewport?;
        Some((self.preview()?.full, (vp.0 as f32, vp.1 as f32)))
    }

    /// `anchor` — физические координаты внутри окна, по умолчанию центр.
    fn zoom_to(&mut self, scale: f32, anchor: Option<(f32, f32)>, cx: &mut Context<Self>) {
        if let Some((image, vp)) = self.geometry() {
            let anchor = anchor.unwrap_or((vp.0 / 2.0, vp.1 / 2.0));
            self.view.zoom_at(scale, anchor, image, vp);
            if self.view.zoom == Zoom::Fit {
                self.drop_full();
            }
            cx.notify();
        }
    }

    fn zoom_by(&mut self, factor: f32, anchor: Option<(f32, f32)>, cx: &mut Context<Self>) {
        if let Some((image, vp)) = self.geometry() {
            self.zoom_to(self.view.scale(image, vp) * factor, anchor, cx);
        }
    }

    /// Масштаб, при котором фото показано в родном размере (100%).
    fn actual_scale(&self) -> f32 {
        self.preview()
            .map_or(1.0, |p| p.nominal.0 as f32 / p.full.0 as f32)
    }

    fn actual_size(&mut self, cx: &mut Context<Self>) {
        self.zoom_to(self.actual_scale(), None, cx);
    }

    fn fit(&mut self, cx: &mut Context<Self>) {
        self.view = View::default();
        self.drop_full();
        cx.notify();
    }

    fn pan(&mut self, delta: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        if let Some((image, vp)) = self.geometry() {
            let s = window.scale_factor();
            let (dx, dy) = (f32::from(delta.x) * s, f32::from(delta.y) * s);
            self.view.pan(dx, dy, image, vp);
            cx.notify();
        }
    }

    fn toggle_info(&mut self, cx: &mut Context<Self>) {
        self.show_info = !self.show_info;
        self.load_info(cx);
        cx.notify();
    }

    /// Текущий файл, если на экране уже он, а не прежнее фото: удалять и копировать вслепую нельзя.
    fn visible(&self) -> Option<PathBuf> {
        let path = self.current()?;
        self.previews.contains_key(path).then(|| path.clone())
    }

    fn trash(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.visible() else {
            return;
        };
        let job = cx.background_spawn({
            let path = path.clone();
            async move { trash::delete(&path) }
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.toast(tr("Moved to trash", "Перемещено в корзину"), cx);
                    let Some(i) = this.files.iter().position(|f| *f == path) else {
                        return;
                    };
                    let was_current = i == this.index;
                    this.files.remove(i);
                    if i < this.index || this.index >= this.files.len() {
                        this.index = this.index.saturating_sub(1);
                    }
                    if was_current {
                        this.changed(cx);
                    }
                    cx.notify();
                }
                Err(err) => {
                    let text = tr("Could not move to trash", "Не удалось удалить");
                    this.toast(format!("{text}: {err}"), cx);
                }
            });
        })
        .detach();
    }

    /// GPUI на Wayland кладёт в буфер только текст, поэтому картинку отдаёт `wl-copy`.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.visible() else {
            return;
        };
        let job = cx.background_spawn(async move {
            let (mime, bytes) = decode::clipboard(&path)?;
            let mut child = std::process::Command::new("wl-copy")
                .args(["--type", mime])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            // Канал закрывается сразу после записи, иначе wl-copy ждал бы конца данных.
            child.stdin.take().context("wl-copy")?.write_all(&bytes)?;
            let status = child.wait()?;
            anyhow::ensure!(status.success(), "wl-copy: {status}");
            anyhow::Ok(())
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => this.toast(tr("Copied", "Скопировано"), cx),
                Err(err) => {
                    let text = tr("Could not copy", "Не удалось скопировать");
                    this.toast(format!("{text}: {err}"), cx);
                }
            });
        })
        .detach();
    }

    fn open_dialog(&mut self, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await {
                let _ = this.update(cx, |this, cx| this.open_all(paths, cx));
            }
        })
        .detach();
    }

    fn toast(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.toast = Some(text.into());
        self.toast_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_TIMEOUT).await;
            let _ = this.update(cx, |this, cx| {
                this.toast = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Показывает панель и прячет её, когда мышь замрёт.
    fn wake_controls(&mut self, cx: &mut Context<Self>) {
        if !self.controls {
            self.controls = true;
            cx.notify();
        }
        self.controls_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CONTROLS_TIMEOUT).await;
            let _ = this.update(cx, |this, cx| {
                if !this.controls_hovered && !this.files.is_empty() {
                    this.controls = false;
                    cx.notify();
                }
            });
        }));
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &event.keystroke.modifiers;
        if m.control {
            match event.keystroke.key.as_str() {
                "c" => self.copy(cx),
                "o" => self.open_dialog(cx),
                "q" | "w" => window.remove_window(),
                _ => {}
            }
            return;
        }
        if m.alt || m.platform {
            return;
        }
        match event.keystroke.key.as_str() {
            "right" | "space" | "pagedown" => self.step(true, cx),
            "left" | "backspace" | "pageup" => self.step(false, cx),
            "home" => self.go(0, cx),
            "end" => self.go(self.files.len().saturating_sub(1), cx),
            "+" | "=" | "up" => self.zoom_by(ZOOM_STEP, None, cx),
            "-" | "down" => self.zoom_by(1.0 / ZOOM_STEP, None, cx),
            "0" => self.fit(cx),
            "1" => self.actual_size(cx),
            "r" if !event.is_held => self.rotate(!m.shift, cx),
            "f" | "f11" if !event.is_held => window.toggle_fullscreen(),
            "i" if !event.is_held => self.toggle_info(cx),
            "delete" if !event.is_held => self.trash(cx),
            "escape" if window.is_fullscreen() => window.toggle_fullscreen(),
            "escape" | "q" => window.remove_window(),
            _ => {}
        }
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &Window, cx: &mut Context<Self>) {
        let anchor = Some(physical(event.position, window));
        match event.delta {
            ScrollDelta::Lines(d) => self.zoom_by(WHEEL_STEP.powf(d.y.clamp(-9., 9.)), anchor, cx),
            ScrollDelta::Pixels(d) if event.modifiers.control => {
                self.zoom_by((f32::from(d.y) * 0.01).exp(), anchor, cx)
            }
            // Тачпад: два пальца двигают приближенное фото.
            ScrollDelta::Pixels(d) => self.pan(d, window, cx),
        }
    }

    // -- отрисовка -----------------------------------------------------------

    /// Вызывается при раскладке: здесь впервые известен настоящий размер окна.
    fn layout(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Quad> {
        let preview = self.preview().cloned();
        if let Some(p) = &preview {
            let image = self.frame.as_ref().unwrap_or(&p.image);
            self.shown = Some((image.clone(), p.full));
        } else if self.current().is_none_or(|c| self.previews.contains_key(c)) {
            // Фото не осталось или файл не читается: вместо картинки будет сообщение.
            self.shown = None;
        }
        let shown = self.shown.clone();
        self.garbage.retain(|image| {
            let keep = shown.as_ref().is_some_and(|(s, _)| Arc::ptr_eq(s, image));
            if !keep {
                let _ = window.drop_image(image.clone());
            }
            keep
        });
        let s = window.scale_factor();
        let vp = (
            f32::from(bounds.size.width) * s,
            f32::from(bounds.size.height) * s,
        );
        let target = (vp.0.round().max(1.) as u32, vp.1.round().max(1.) as u32);
        if self.viewport != Some(target) {
            self.viewport = Some(target);
            // Не перечитываем файл на каждый пиксель, пока окно тянут за край.
            let first = self.previews.is_empty();
            cx.spawn(async move |this, cx| {
                if !first {
                    let pause = Duration::from_millis(150);
                    cx.background_executor().timer(pause).await;
                }
                let _ = this.update(cx, |this, cx| {
                    if this.viewport == Some(target) {
                        this.load_around(cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        let Some((base, full)) = shown else {
            return Vec::new();
        };
        self.view.clamp(full, vp);
        let rect = self.view.rect(full, vp);
        let to_window = |x0: f32, y0: f32, x1: f32, y1: f32| {
            // Общие края соседних плиток округляются одинаково — щелей нет.
            let (x0, y0, x1, y1) = (x0.round(), y0.round(), x1.round(), y1.round());
            Bounds {
                origin: bounds.origin + point(px(x0 / s), px(y0 / s)),
                size: size(px((x1 - x0) / s), px((y1 - y0) / s)),
            }
        };
        let whole = to_window(rect.x, rect.y, rect.x + rect.w, rect.y + rect.h);
        let mut quads = vec![(whole, whole, base)];
        // Новое фото ещё читается, на экране прежнее.
        let Some(preview) = preview else {
            return quads;
        };

        // Уменьшенной копии не хватает — нужны настоящие пиксели.
        if !preview.animated
            && rect.w > preview.size.0 as f32 * 1.02
            && preview.size != preview.full
        {
            self.load_full(cx);
            self.push_tiles(&mut quads, rect, vp, to_window, window);
        }
        quads
    }

    fn push_tiles(
        &mut self,
        quads: &mut Vec<Quad>,
        rect: Rect,
        vp: (f32, f32),
        to_window: impl Fn(f32, f32, f32, f32) -> Bounds<Pixels>,
        window: &mut Window,
    ) {
        let Some(full) = self.full.clone() else {
            return;
        };
        let dims = full.dimensions();
        let scale = rect.w / dims.0 as f32;
        let level = mip_level(scale);
        let (xs, ys) = visible_tiles(dims, rect, vp, level);
        let visible = |&(l, x, y): &TileKey| l == level && xs.contains(&x) && ys.contains(&y);

        if self.tiles.len() > xs.len() * ys.len() + SPARE_TILES {
            self.tiles.retain(|key, tile| {
                let keep = visible(key);
                if !keep {
                    let _ = window.drop_image(tile.image.clone());
                }
                keep
            });
        }
        let side = crate::geometry::TILE << level;
        let mut budget = TILES_PER_FRAME;
        for key in ys
            .clone()
            .flat_map(|y| xs.clone().map(move |x| (level, x, y)))
        {
            let tile = match self.tiles.entry(key) {
                Entry::Occupied(tile) => tile.into_mut(),
                Entry::Vacant(_) if budget == 0 => {
                    window.request_animation_frame();
                    break;
                }
                Entry::Vacant(slot) => {
                    budget -= 1;
                    let (pixels, area) = decode::tile(&full, key.0, key.1, key.2);
                    let image = texture(pixels);
                    slot.insert(Tile { image, area })
                }
            };
            let map = |x0: u32, y0: u32, x1: u32, y1: u32| {
                to_window(
                    rect.x + x0 as f32 * scale,
                    rect.y + y0 as f32 * scale,
                    rect.x + x1 as f32 * scale,
                    rect.y + y1 as f32 * scale,
                )
            };
            let [ax, ay, aw, ah] = tile.area;
            let (x0, y0) = (key.1 * side, key.2 * side);
            let shown = map(x0, y0, (x0 + side).min(dims.0), (y0 + side).min(dims.1));
            quads.push((shown, map(ax, ay, ax + aw, ay + ah), tile.image.clone()));
        }
    }

    fn button(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        keys: &'static str,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> IconButton {
        IconButton::new(id, icon)
            .style(ui::ButtonStyle::Subtle)
            .size(ui::ButtonSize::Large)
            .tooltip(Tooltip::with_meta(label, keys))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| action(this, window, cx)))
    }

    fn render_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let single = self.files.len() < 2;
        let percent = self.geometry().map_or(String::new(), |(image, vp)| {
            format!(
                "{:.0}%",
                self.view.scale(image, vp) / self.actual_scale() * 100.0
            )
        });
        let full_icon = if window.is_fullscreen() {
            IconName::Minimize
        } else {
            IconName::Maximize
        };
        let separator = || Divider::vertical().length(px(18.));
        h_flex()
            .id("toolbar")
            .occlude()
            .items_center()
            .gap(Spacing::XSmall.pixels())
            .p(Spacing::Small.pixels())
            .panel_surface(cx)
            .shadow(ElevationIndex::ModalSurface.shadow(cx))
            .on_hover(cx.listener(|this, hovered, _, cx| {
                this.controls_hovered = *hovered;
                this.wake_controls(cx);
            }))
            .child(
                self.button(
                    "prev",
                    IconName::ChevronLeft,
                    tr("Previous", "Назад"),
                    "←",
                    cx,
                    |t, _, cx| t.step(false, cx),
                )
                .disabled(single),
            )
            .child(
                Label::new(format!("{} / {}", self.index + 1, self.files.len()))
                    .size(TextSize::Small)
                    .color(Color::Muted),
            )
            .child(
                self.button(
                    "next",
                    IconName::ChevronRight,
                    tr("Next", "Вперёд"),
                    "→",
                    cx,
                    |t, _, cx| t.step(true, cx),
                )
                .disabled(single),
            )
            .child(separator())
            .child(self.button(
                "out",
                IconName::Dash,
                tr("Zoom out", "Уменьшить"),
                "−",
                cx,
                |t, _, cx| t.zoom_by(1.0 / ZOOM_STEP, None, cx),
            ))
            .child(
                div()
                    .id("percent")
                    .w(px(44.))
                    .flex()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        if this.view.zoom == Zoom::Fit {
                            this.actual_size(cx)
                        } else {
                            this.fit(cx)
                        }
                    }))
                    .child(Label::new(percent).size(TextSize::Small)),
            )
            .child(self.button(
                "in",
                IconName::Plus,
                tr("Zoom in", "Увеличить"),
                "+",
                cx,
                |t, _, cx| t.zoom_by(ZOOM_STEP, None, cx),
            ))
            .child(separator())
            .child(self.button(
                "left",
                IconName::RotateCcw,
                tr("Rotate left", "Повернуть влево"),
                "Shift+R",
                cx,
                |t, _, cx| t.rotate(false, cx),
            ))
            .child(self.button(
                "right",
                IconName::RotateCw,
                tr("Rotate right", "Повернуть вправо"),
                "R",
                cx,
                |t, _, cx| t.rotate(true, cx),
            ))
            .child(separator())
            .child(self.button(
                "copy",
                IconName::Copy,
                tr("Copy", "Копировать"),
                "Ctrl+C",
                cx,
                |t, _, cx| t.copy(cx),
            ))
            .child(
                self.button(
                    "info",
                    IconName::Info,
                    tr("Details", "Сведения"),
                    "I",
                    cx,
                    |t, _, cx| t.toggle_info(cx),
                )
                .toggle_state(self.show_info),
            )
            .child(self.button(
                "trash",
                IconName::Trash,
                tr("Move to trash", "В корзину"),
                "Delete",
                cx,
                |t, _, cx| t.trash(cx),
            ))
            .child(self.button(
                "full",
                full_icon,
                tr("Full screen", "Полный экран"),
                "F",
                cx,
                |_, window, _| window.toggle_fullscreen(),
            ))
    }

    fn render_info(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("info-panel")
            .occlude()
            .absolute()
            .top(px(68.))
            .right(Spacing::Large.pixels())
            .w(px(280.))
            .gap(Spacing::Medium.pixels())
            .p(surface_padding())
            .panel_surface(cx)
            .shadow(ElevationIndex::ModalSurface.shadow(cx))
            .children(self.info.iter().map(|(label, value)| {
                v_flex()
                    .child(
                        Label::new(*label)
                            .size(TextSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(Label::new(value.clone()).size(TextSize::Small))
            }))
    }

    fn render_message(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (icon, title, detail) = match self.current() {
            None => (
                IconName::Image,
                tr("Open an image", "Откройте изображение"),
                tr(
                    "Drop a file here or press Ctrl+O",
                    "Перетащите файл сюда или нажмите Ctrl+O",
                )
                .into(),
            ),
            Some(path) => match self.previews.get(path)? {
                Ok(_) => return None,
                Err(err) => (
                    IconName::Warning,
                    tr("Cannot show this image", "Не удалось показать изображение"),
                    err.clone(),
                ),
            },
        };
        let empty = self.files.is_empty();
        Some(
            v_flex()
                .id("message")
                .absolute()
                .inset_0()
                .items_center()
                .justify_center()
                .gap(Spacing::Medium.pixels())
                .when(empty, |d| {
                    d.cursor_pointer()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.open_dialog(cx)))
                })
                .child(Icon::new(icon).size(IconSize::XXLarge).color(Color::Muted))
                .child(Label::new(title).size(TextSize::Large))
                .child(Label::new(detail).size(TextSize::Small).color(Color::Muted))
                .into_any_element(),
        )
    }
}

fn physical(p: Point<Pixels>, window: &Window) -> (f32, f32) {
    let s = window.scale_factor();
    (f32::from(p.x) * s, f32::from(p.y) * s)
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self
            .current()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let title = name
            .clone()
            .unwrap_or_else(|| tr("Photos", "Просмотр фото").into());
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }

        let theme = cx.theme();
        let (background, text, font_size) = (
            theme.colors().background,
            theme.colors().text,
            theme.font_size,
        );
        window.set_rem_size(font_size);
        let zoomed = self.view.zoom != Zoom::Fit;
        // В узком окне имени рядом с панелью не поместиться; оно есть в заголовке и сведениях.
        let roomy = window.viewport_size().width > px(760.);
        let entity = cx.entity();

        div()
            .id("viewer")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(background)
            .text_color(text)
            .font_family("Noto Sans")
            .text_size(font_size)
            .cursor(match (self.drag.is_some(), zoomed) {
                (true, _) => CursorStyle::ClosedHand,
                (_, true) => CursorStyle::OpenHand,
                _ => CursorStyle::Arrow,
            })
            .on_key_down(cx.listener(Self::key))
            .on_scroll(cx.listener(|this, e, window, cx| this.scroll(e, window, cx)))
            .on_pinch(cx.listener(|this, e: &PinchEvent, window, cx| {
                this.zoom_by(1.0 + e.delta, Some(physical(e.position, window)), cx)
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, window, cx| {
                    if e.click_count == 2 && !this.files.is_empty() {
                        window.toggle_fullscreen();
                    } else if this.view.zoom != Zoom::Fit {
                        this.drag = Some(e.position);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                match (this.drag, e.pressed_button) {
                    (Some(from), Some(MouseButton::Left)) => {
                        this.drag = Some(e.position);
                        this.pan(e.position - from, window, cx);
                    }
                    (Some(_), _) => {
                        this.drag = None;
                        cx.notify();
                    }
                    _ => this.wake_controls(cx),
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.open_all(paths.paths().to_vec(), cx);
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        entity.update(cx, |this, cx| this.layout(bounds, window, cx))
                    },
                    |_, quads, window, _| {
                        for (shown, whole, image) in quads {
                            let _ = window.paint_image(
                                shown,
                                whole,
                                Corners::default(),
                                image,
                                0,
                                false,
                            );
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(self.render_message(cx))
            // Панель сверху: снизу поверх окон лежит док Conchy.
            .when(self.controls && !self.files.is_empty(), |d| {
                d.child(
                    h_flex()
                        .absolute()
                        .top(Spacing::Large.pixels())
                        .left_0()
                        .w_full()
                        .items_center()
                        .justify_center()
                        // Имя слева и равная ему распорка справа держат панель по центру.
                        .when(roomy, |d| {
                            d.px(Spacing::Large.pixels())
                                .gap(Spacing::Medium.pixels())
                                .child(h_flex().flex_1().min_w_0().children(name.map(|name| {
                                    div()
                                        .max_w_full()
                                        .overflow_hidden()
                                        .px(Spacing::Large.pixels())
                                        .py(Spacing::Small.pixels())
                                        .panel_surface(cx)
                                        .child(Label::new(name).size(TextSize::Small).truncate())
                                })))
                        })
                        .child(self.render_toolbar(window, cx))
                        .when(roomy, |d| d.child(div().flex_1().min_w_0())),
                )
            })
            .when(self.show_info && !self.files.is_empty(), |d| {
                d.child(self.render_info(cx))
            })
            .children(self.toast.clone().map(|text| {
                h_flex()
                    .absolute()
                    .top(px(68.))
                    .w_full()
                    .justify_center()
                    .child(
                        div()
                            .px(Spacing::Large.pixels())
                            .py(Spacing::Medium.pixels())
                            .panel_surface(cx)
                            .child(Label::new(text).size(TextSize::Small)),
                    )
            }))
    }
}
