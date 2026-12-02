use std::sync::LazyLock;

use krilla::{
    Document as Writer, color::rgb, geom::Point, num::NormalizedF32, page::PageSettings,
    paint::Fill, text::Font,
};

use crate::{
    A4_HEIGHT_PT, A4_WIDTH_PT, Document, FONT, MARGIN_PT, MAX_PAGES, PageLayout, RenderError,
    Style, layout::FOOTER_BASELINE, paginate,
};

pub const MAX_PDF_BYTES: usize = 64 * 1024 * 1024;
static FONT_FACE: LazyLock<Option<Font>> = LazyLock::new(|| Font::new(FONT.into(), 0));

/// A complete, validated PDF. Only this type can be submitted to the system queue.
pub struct PdfDocument(Vec<u8>);

impl PdfDocument {
    /// Produces bytes from the same bounded pagination used by the document preview.
    pub fn render(document: Document<'_>) -> Result<Self, RenderError> {
        Self::from_layout(&paginate(document)?)
    }

    pub fn from_layout(layout: &PageLayout) -> Result<Self, RenderError> {
        let page_count = layout.pages().len();
        if page_count == 0 || page_count > MAX_PAGES {
            return Err(RenderError::Limit);
        }
        let font = FONT_FACE.as_ref().ok_or(RenderError::Font)?;
        let shaper = crate::shape::Shaper::new()?;
        let mut writer = Writer::new();
        for (index, item) in layout.pages().iter().enumerate() {
            let settings =
                PageSettings::from_wh(A4_WIDTH_PT, A4_HEIGHT_PT).ok_or(RenderError::Pdf)?;
            let mut page = writer.start_page_with(settings);
            let mut surface = page.surface();
            for line in item.lines() {
                let ink = match line.style {
                    Style::Title | Style::Heading => rgb::Color::new(20, 32, 49),
                    Style::Metadata => rgb::Color::new(60, 69, 82),
                    Style::Body => rgb::Color::new(25, 25, 25),
                };
                surface.set_fill(Some(Fill {
                    paint: ink.into(),
                    opacity: NormalizedF32::ONE,
                    rule: Default::default(),
                }));
                surface.draw_glyphs(
                    Point::from_xy(MARGIN_PT, line.baseline_pt),
                    &line.shape.glyphs,
                    font.clone(),
                    &line.text,
                    line.style.size(),
                    false,
                );
            }
            surface.set_fill(Some(Fill {
                paint: rgb::Color::new(60, 69, 82).into(),
                opacity: NormalizedF32::ONE,
                rule: Default::default(),
            }));
            let footer = format!("第 {} / {} 页", index + 1, page_count);
            let footer_glyphs = shaper.line(&footer)?;
            surface.draw_glyphs(
                Point::from_xy(MARGIN_PT, FOOTER_BASELINE),
                &footer_glyphs.glyphs,
                font.clone(),
                &footer,
                9.5,
                false,
            );
            surface.finish();
            page.finish();
        }
        let bytes = writer.finish().map_err(|_| RenderError::Pdf)?;
        if bytes.len() > MAX_PDF_BYTES {
            return Err(RenderError::Limit);
        }
        if !bytes.starts_with(b"%PDF-") || !bytes.trim_ascii_end().ends_with(b"%%EOF") {
            return Err(RenderError::Pdf);
        }
        Ok(Self(bytes))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}
