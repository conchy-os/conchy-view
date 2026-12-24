//! Список картинок в папке открытого файла, в «человеческом» порядке (img2 раньше img10).

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

const EXTENSIONS: &[&str] = &[
    "png", "apng", "jpg", "jpeg", "jpe", "jfif", "gif", "webp", "bmp", "tif", "tiff", "ico", "qoi",
    "tga", "pnm", "pbm", "pgm", "ppm", "pam", "hdr", "exr", "ff", "jxl", "svg", "svgz", "avif",
    "avifs",
];

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
        || crate::raw::is_raw(path)
}

pub fn list(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_image(p) && !p.is_dir())
        .map(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            (name.to_lowercase(), p)
        })
        .collect();
    files.sort_by(|a, b| natural(&a.0, &b.0).then_with(|| a.1.cmp(&b.1)));
    files.into_iter().map(|(_, p)| p).collect()
}

fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        let (Some(x), Some(y)) = (a.chars().next(), b.chars().next()) else {
            return a.len().cmp(&b.len());
        };
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (na, ra) = split_number(a);
            let (nb, rb) = split_number(b);
            let order = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if order != Ordering::Equal {
                return order;
            }
            (a, b) = (ra, rb);
        } else {
            if x != y {
                return x.cmp(&y);
            }
            (a, b) = (&a[x.len_utf8()..], &b[y.len_utf8()..]);
        }
    }
}

/// Число в начале строки без ведущих нулей и остаток.
fn split_number(s: &str) -> (&str, &str) {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    (s[..end].trim_start_matches('0'), &s[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_numbers_naturally_and_skips_other_files() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "img10.png",
            "IMG2.JPG",
            "img1.png",
            "notes.txt",
            "Фото.webp",
        ] {
            std::fs::write(dir.path().join(f), "").unwrap();
        }
        std::fs::create_dir(dir.path().join("папка.png")).unwrap();
        let names: Vec<_> = list(dir.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["img1.png", "IMG2.JPG", "img10.png", "Фото.webp"]);
    }

    #[test]
    fn leading_zeros_do_not_matter() {
        assert_eq!(natural("a007b", "a7c"), Ordering::Less);
        assert_eq!(natural("a", "ab"), Ordering::Less);
    }
}
