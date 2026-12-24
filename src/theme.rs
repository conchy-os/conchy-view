//! Тема Conchy: те же слои `theme.kdl`, что читает conchy-shell, с обновлением на лету.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow};
use futures::StreamExt as _;
use gpui::App;
use inotify::{Inotify, WatchMask};
use kdl::{KdlDocument, KdlValue};
use serde_json::{Map, Value};
use ui::{StoredTheme, Theme};

const FILE: &str = "theme.kdl";
/// Заводская тема conchy-shell — если в системе нет ни одного слоя.
const BUILTIN: &str = include_str!("../data/theme.kdl");

fn env_dir(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| default.into(), PathBuf::from)
}

fn user_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|d| d.join("conchy"))
}

fn load() -> anyhow::Result<Theme> {
    let mut layers = vec![
        env_dir("CONCHY_DEFAULTS_DIR", "/usr/share/conchy/defaults"),
        env_dir("CONCHY_SYSTEM_CONFIG_DIR", "/etc/conchy"),
    ];
    layers.extend(user_dir());
    let mut merged = parse(BUILTIN)?;
    for path in layers.iter().map(|d| d.join(FILE)) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            merge(
                &mut merged,
                parse(&text).with_context(|| path.display().to_string())?,
            );
        }
    }
    into_theme(merged)
}

fn into_theme(values: Map<String, Value>) -> anyhow::Result<Theme> {
    Ok(serde_json::from_value::<StoredTheme>(Value::Object(values))?.into_theme())
}

fn parse(text: &str) -> anyhow::Result<Map<String, Value>> {
    let doc: KdlDocument = text.parse().map_err(|e: kdl::KdlError| anyhow!("{e}"))?;
    Ok(to_map(&doc))
}

fn to_map(doc: &KdlDocument) -> Map<String, Value> {
    doc.nodes()
        .iter()
        .filter_map(|node| {
            let value = match node.children() {
                Some(children) => Value::Object(to_map(children)),
                None => match node.entries().first()?.value() {
                    KdlValue::Bool(b) => (*b).into(),
                    KdlValue::Null => Value::Null,
                    v => v
                        .as_string()
                        .map(Value::from)
                        .or_else(|| v.as_i64().map(Value::from))
                        .or_else(|| v.as_f64().map(Value::from))?,
                },
            };
            Some((node.name().value().to_owned(), value))
        })
        .collect()
}

fn merge(base: &mut Map<String, Value>, over: Map<String, Value>) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(b)), Value::Object(o)) => merge(b, o),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Ставит тему и следит за файлом пользователя. Битый файл оставляет прежнюю тему.
pub fn init(cx: &mut App) {
    match load() {
        Ok(theme) => Theme::set(theme, cx),
        Err(err) => {
            eprintln!("conchy-view: {FILE}: {err:#}");
            Theme::set(parse(BUILTIN).and_then(into_theme).unwrap_or_default(), cx);
        }
    }
    let Some(dir) = user_dir().filter(|d| d.is_dir()) else {
        return;
    };
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    std::thread::spawn(move || watch(&dir, || tx.unbounded_send(()).is_ok()));
    cx.spawn(async move |cx| {
        while rx.next().await.is_some() {
            match load() {
                Ok(theme) => cx.update(|cx| Theme::set(theme, cx)),
                Err(err) => eprintln!("conchy-view: {FILE}: {err:#}"),
            }
        }
    })
    .detach();
}

/// Спит в ядре, пока файл не изменится, — в простое процессор не тратится.
fn watch(dir: &Path, changed: impl Fn() -> bool) {
    let Ok(mut inotify) = Inotify::init() else {
        return;
    };
    let mask = WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO;
    if inotify.watches().add(dir, mask).is_err() {
        return;
    }
    let mut buffer = [0; 4096];
    while let Ok(events) = inotify.read_events_blocking(&mut buffer) {
        if events.into_iter().any(|e| e.name == Some(FILE.as_ref())) && !changed() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_theme_is_the_shell_default() {
        let theme = into_theme(parse(BUILTIN).unwrap()).unwrap();
        assert_eq!(theme.name, "Eclipse");
        assert!(theme.appearance().is_dark());
    }

    #[test]
    fn user_layer_overrides_single_keys() {
        let mut base = parse(BUILTIN).unwrap();
        merge(
            &mut base,
            parse("radius_scale 1\nbase16 { base0d \"#ff0000\"; }").unwrap(),
        );
        let theme = into_theme(base).unwrap();
        assert_eq!(theme.radius_scale, 1.0);
        assert_eq!(theme.colors().accent, gpui::rgb(0xff0000).into());
        assert_eq!(theme.colors().background, gpui::rgb(0x000000).into());
    }
}
