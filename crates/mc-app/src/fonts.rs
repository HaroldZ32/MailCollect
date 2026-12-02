//! Font loading for the UI.
//!
//! AC-M1-20 requires Chinese labels and Chinese body text to render without
//! tofu, so the shell registers a CJK-capable family as the application
//! default instead of trusting whatever the platform hands to `cosmic-text`
//! (`iced`'s text stack). The family is Noto Sans CJK SC, the family the
//! reference design uses (`tokens.css`: `PingFang SC`, `Microsoft YaHei`).
//!
//! The startup order is the explicit `MC_APP_CJK_FONT` override, the optional
//! `assets/fonts/NotoSansCJKsc-Regular.otf` sidecar, then the bundled font.
//! iced still uses its platform fallback for glyphs outside the selected face.

use iced::Font;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

/// The CJK family the shell asks for by name.
pub const CJK_FAMILY: &str = "Noto Sans CJK SC";

/// Environment variable that points at an explicit font file.
pub const FONT_ENV: &str = "MC_APP_CJK_FONT";

const SIDECAR_FONT: &str = "assets/fonts/NotoSansCJKsc-Regular.otf";
const EMBEDDED_FONT: &[u8] = include_bytes!("../assets/fonts/NotoSansCJKsc-Regular.otf");

/// The [`Font`] handle the shell sets as the application default.
pub const fn cjk_font() -> Font {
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
            paths.push(dir.join(SIDECAR_FONT));
        }
    }

    paths.push(PathBuf::from(SIDECAR_FONT));

    let mut deduped = Vec::with_capacity(paths.len());
    for path in paths {
        if !deduped.contains(&path) {
            deduped.push(path);
        }
    }
    deduped
}

pub fn load_cjk_font() -> Cow<'static, [u8]> {
    load_from_candidates(candidates())
}

fn load_from_candidates(paths: impl IntoIterator<Item = PathBuf>) -> Cow<'static, [u8]> {
    for path in paths {
        if let Some(bytes) = read_font(&path) {
            tracing::info!(font = %path.display(), "CJK font loaded");
            return Cow::Owned(bytes);
        }
    }

    tracing::info!(family = CJK_FAMILY, "embedded CJK font loaded");
    Cow::Borrowed(EMBEDDED_FONT)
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
        assert!(candidates.iter().any(|path| path.ends_with(SIDECAR_FONT)));
    }

    #[test]
    fn bundled_path_is_a_candidate_even_without_an_override() {
        let candidates = candidates_from(None);
        assert!(candidates.iter().any(|path| path.ends_with(SIDECAR_FONT)));
        assert!(candidates.len() >= 2);
    }

    #[test]
    fn the_binary_supplies_an_embedded_open_type_font_without_sidecars() {
        let font = load_from_candidates([]);
        assert!(matches!(font, Cow::Borrowed(_)));
        assert!(font.starts_with(b"OTTO"));
        assert!(looks_like_font(&font));
    }

    #[test]
    fn the_default_font_asks_for_the_cjk_family() {
        assert_eq!(cjk_font(), Font::with_name(CJK_FAMILY));
    }
}
