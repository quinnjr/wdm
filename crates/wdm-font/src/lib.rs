//! Finds a font without fontconfig, for the text that wdm draws itself and for the
//! reference greeter. Both are useless without text, and neither can choose what a
//! system has installed.

use std::panic::catch_unwind;
use std::path::Path;
use std::sync::OnceLock;

use fontdue::{Font, FontSettings};

/// Fonts to try, in order. Any of these being present is enough; wdm does not
/// depend on a particular one because a minimal system may have only one.
///
/// ponytail: a hard-coded list rather than fontconfig, and any font that has letters
/// where none of these is installed (see [`any_font`]). Nothing renders in a script
/// the face does not cover. The upgrade path is `fontconfig`'s `FcFontMatch` for
/// `sans-serif`, which is one dependency and one call; it is not taken because this is
/// also the path that runs when everything else has already failed, and a library that
/// reads caches, opens config files and can itself fail is a poor thing to reach for
/// there.
const FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/TTF/Inter-Regular.ttf",
];

/// Where distributions install fonts, each package in a directory of its own.
const FONT_ROOT: &str = "/usr/share/fonts";

/// Font files that [`any_font`] tries at most, since this runs in wdm's event loop and
/// before the first frame of the greeter. Families for all scripts come as dozens of
/// files, most of them without Latin letters.
const MAX_FONTS_TRIED: usize = 64;

/// The largest font file that is read. `fontdue` loads every glyph at once: a font for
/// all of Chinese takes it a second and hundreds of megabytes.
const MAX_FONT_SIZE: u64 = 4 << 20;

/// The font for all text, found once: `None` if there is no usable one.
pub fn font() -> Option<&'static Font> {
    static FONT: OnceLock<Option<Font>> = OnceLock::new();

    FONT.get_or_init(|| {
        for path in FONT_CANDIDATES {
            if let Some(font) = load(Path::new(path)) {
                return Some(font);
            }
        }
        any_font(Path::new(FONT_ROOT))
    })
    .as_ref()
}

/// Whether `path` is an ordinary file of a size that [`load`] reads.
fn is_loadable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|it| it.is_file() && it.len() <= MAX_FONT_SIZE)
}

/// The font in the file `path`, if it is a usable one with letters.
fn load(path: &Path) -> Option<Font> {
    if !is_loadable(path) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    // `fontdue` panics on some damaged files, and this is no place to die for one.
    let font = catch_unwind(|| {
        // Asked first, as `fontdue` takes a hundred times as long.
        if !has_letters(&bytes) {
            return None;
        }
        Font::from_bytes(bytes, FontSettings::default()).ok()
    });
    let Ok(Some(font)) = font else {
        log::debug!("{} is not a usable font with letters", path.display());
        return None;
    };
    log::debug!("using font {}", path.display());
    Some(font)
}

fn has_letters(font: &[u8]) -> bool {
    ttf_parser::Face::parse(font, 0).is_ok_and(|face| {
        ('a'..='z')
            .chain('A'..='Z')
            .all(|c| face.glyph_index(c).is_some_and(|glyph| glyph.0 != 0))
    })
}

/// A font below `root` that has letters, plain faces first.
fn any_font(root: &Path) -> Option<Font> {
    let mut found = Vec::new();
    let mut directories = vec![(root.to_owned(), 0)];
    while let Some((directory, depth)) = directories.pop() {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let path = entry.path();
            // Not `Path::is_dir`, which would follow a link in circles.
            let is_directory = entry.file_type().is_ok_and(|it| it.is_dir());
            let extension = path.extension().and_then(|it| it.to_str());
            if is_directory && depth < 4 {
                directories.push((path, depth + 1));
            } else if matches!(extension, Some("ttf" | "otf" | "ttc")) {
                found.push(path);
            }
        }
    }

    found.sort_by_cached_key(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let is_special = [
            "Italic", "Oblique", "Mono", "Emoji", "Symbol", "Icon", "Math",
        ]
        .iter()
        .any(|it| name.contains(it));
        (is_special, !name.contains("Regular"), path.clone())
    });
    found
        .iter()
        .filter(|path| is_loadable(path))
        .take(MAX_FONTS_TRIED)
        .find_map(|path| load(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_font_is_found_wherever_it_is_installed() {
        let root = tempfile::tempdir().unwrap();
        assert!(any_font(root.path()).is_none());

        let directory = root.path().join("some/family");
        std::fs::create_dir_all(&directory).unwrap();
        std::os::unix::fs::symlink(root.path(), directory.join("circle")).unwrap();
        std::fs::write(directory.join("A-Regular.ttf"), "no font").unwrap();
        assert!(any_font(root.path()).is_none());

        // Too large to be read, however much of a font it is.
        let large = std::fs::File::create(directory.join("Large.ttf")).unwrap();
        large.set_len(MAX_FONT_SIZE + 1).unwrap();
        assert!(!is_loadable(&directory.join("Large.ttf")));
        assert!(!is_loadable(&directory));

        let Some(path) = FONT_CANDIDATES.iter().find(|it| Path::new(it).exists()) else {
            return; // None to try it with on this machine.
        };
        std::fs::copy(path, directory.join("B.ttf")).unwrap();
        assert!(any_font(root.path()).is_some());
    }
}
