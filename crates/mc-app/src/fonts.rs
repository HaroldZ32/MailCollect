//! Font loading for the UI.
//!
//! AC-M1-20 requires Chinese labels and Chinese body text to render without
//! tofu, so the shell registers a CJK-capable family as the application
//! default instead of trusting whatever the platform hands to `cosmic-text`
//! (`iced`'s text stack). The family is Noto Sans CJK SC, the family the
//! reference design uses (`tokens.css`: `PingFang SC`, `Microsoft YaHei`).
//!
//! The bytes are looked up at startup, in this order:
//!
//! 1. `MC_APP_CJK_FONT`, an explicit file path (packaging and tests),
//! 2. `assets/fonts/NotoSansCJKsc-Regular.otf` next to the running binary and
//!    in the repository root (the bundle a packaging lane ships),
//! 3. the platform's installed Noto CJK files (Linux, macOS, Windows).
//!
//! When nothing is found the shell still starts: `iced` falls back to the
//! system default family and [`load_cjk_font`] reports [`None`], which the
//! caller surfaces as a startup warning instead of a blank window.

use iced::Font;
use std::path::{Path, PathBuf};

/// The CJK family the shell asks for by name.
pub const CJK_FAMILY: &str = "Noto Sans CJK SC";

/// Environment variable that points at an explicit font file.
pub const FONT_ENV: &str = "MC_APP_CJK_FONT";

/// Repo-relative location a packaged build ships the font at.
pub const BUNDLED_FONT: &str = "assets/fonts/NotoSansCJKsc-Regular.otf";

/// Paths the desktop packaging targets install the family at.
pub const SYSTEM_FONTS: &[&str] = &[
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/Library/Fonts/NotoSansCJKsc-Regular.otf",
    "/System/Library/Fonts/NotoSansCJK.ttc",
    "C:\\Windows\\Fonts\\NotoSansCJKsc-Regular.otf",
    "C:\\Windows\\Fonts\\msyh.ttc",
];

/// The [`Font`] handle the shell sets as the application default.
pub fn cjk_font() -> Font {
    Font::with_name(CJK_FAMILY)
}

/// Candidate font files for this process, in lookup order.
pub fn candidates() -> Vec<PathBuf> {
    candidates_from(std::env::var_os(FONT_ENV).map(PathBuf::from))
}

fn candidates_from(env_override: Option<PathBuf>) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Some(path) = env_override {
        paths.push(path);
    }

    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(4) {
            paths.push(dir.join(BUNDLED_FONT));
        }
    }

    paths.push(PathBuf::from(BUNDLED_FONT));
    paths.extend(SYSTEM_FONTS.iter().map(PathBuf::from));

    let mut deduped = Vec::with_capacity(paths.len());
    for path in paths {
        if !deduped.contains(&path) {
            deduped.push(path);
        }
    }
    deduped
}

/// Reads the first candidate that exists and looks like a font file.
pub fn load_cjk_font() -> Option<Vec<u8>> {
    for path in candidates() {
        if let Some(bytes) = read_font(&path) {
            tracing::info!(font = %path.display(), "CJK font loaded");
            return Some(bytes);
        }
    }

    tracing::warn!(
        family = CJK_FAMILY,
        env = FONT_ENV,
        "no CJK font file found; falling back to the system font family"
    );
    None
}

fn read_font(path: &Path) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    looks_like_font(&bytes).then_some(bytes)
}

/// True when `bytes` starts with a known TrueType/OpenType signature
/// (including a TrueType Collection, which is what Noto CJK usually ships as).
pub fn looks_like_font(bytes: &[u8]) -> bool {
    const SIGNATURES: &[&[u8; 4]] = &[b"OTTO", b"ttcf", b"true", b"ttf ", &[0, 1, 0, 0]];

    bytes.len() > 4 && SIGNATURES.iter().any(|sig| bytes.starts_with(*sig))
}

/// A human-readable description of what will be loaded, for the startup log.
pub fn describe() -> String {
    match candidates()
        .into_iter()
        .find(|path| read_font(path).is_some())
    {
        Some(path) => format!("{} ({})", CJK_FAMILY, path.display()),
        None => format!("{CJK_FAMILY} (not found; set {FONT_ENV} or install Noto Sans CJK)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_true_type_and_collection_signatures() {
        assert!(looks_like_font(b"\x00\x01\x00\x00rest"));
        assert!(looks_like_font(b"OTTOrest"));
        assert!(looks_like_font(b"ttcfrest"));
        assert!(looks_like_font(b"truerest"));
    }

    #[test]
    fn rejects_non_font_payloads() {
        assert!(!looks_like_font(b""));
        assert!(!looks_like_font(b"<!DOCTYPE html>"));
        assert!(!looks_like_font(b"\x89PNG"));
    }

    #[test]
    fn env_override_is_tried_first() {
        let override_path = PathBuf::from("/tmp/custom-font.otf");
        let candidates = candidates_from(Some(override_path.clone()));

        assert_eq!(candidates.first(), Some(&override_path));
        assert!(candidates.iter().any(|path| path.ends_with(BUNDLED_FONT)));
    }

    #[test]
    fn bundled_path_is_a_candidate_even_without_an_override() {
        let candidates = candidates_from(None);
        assert!(candidates.iter().any(|path| path.ends_with(BUNDLED_FONT)));
        assert!(candidates.len() >= 2);
    }

    #[test]
    fn the_default_font_asks_for_the_cjk_family() {
        assert_eq!(cjk_font(), Font::with_name(CJK_FAMILY));
    }
}
