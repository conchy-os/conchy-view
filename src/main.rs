//! conchy-view — просмотрщик изображений Conchy OS.

mod avif;
mod decode;
mod folder;
mod geometry;
mod info;
mod lang;
mod raw;
mod theme;
mod view;

use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Bounds, WindowBackgroundAppearance, WindowBounds, WindowOptions, px, size,
};

const HELP: &str = "conchy-view — просмотрщик изображений Conchy OS

Использование: conchy-view [ФАЙЛ…|ПАПКА]

Один файл — листается вся его папка, несколько — только они.

  ← →, Пробел      предыдущее и следующее фото
  колесо, + −      масштаб;  0 — вписать, 1 — 100%
  R, Shift+R       повернуть (файл не меняется)
  F, двойной клик  полный экран
  B                фон: прозрачный, белый, чёрный
  I                сведения о фото
  Ctrl+C           скопировать изображение
  Ctrl+O           открыть файл
  Delete           в корзину
  Esc, Q           выйти

Цвета берутся из темы Conchy (~/.config/conchy/theme.kdl).";

fn main() {
    let mut paths = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("-h" | "--help") => return println!("{HELP}"),
            _ => {
                let path = PathBuf::from(arg);
                paths.push(std::path::absolute(&path).unwrap_or(path));
            }
        }
    }

    gpui_platform::application()
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            theme::init(cx);
            ui::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1100.), px(750.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                app_id: Some("conchy-view".into()),
                window_min_size: Some(size(px(360.), px(240.))),
                window_background: WindowBackgroundAppearance::Transparent,
                ..Default::default()
            };
            let opened = cx.open_window(options, |window, cx| {
                cx.new(|cx| view::Viewer::new(paths, window, cx))
            });
            if let Err(err) = opened {
                eprintln!("conchy-view: {err:#}");
                cx.quit();
            }
            cx.activate(true);
        });
}
