use crate::{
    Document, RenderError,
    projection::blocks,
    shape::{ShapedLine, Shaper, wrap},
};

pub const A4_WIDTH_PT: f32 = 210.0 * 72.0 / 25.4;
pub const A4_HEIGHT_PT: f32 = 297.0 * 72.0 / 25.4;
pub const MARGIN_PT: f32 = 12.0 * 72.0 / 25.4;
pub const MAX_PAGES: usize = 200;
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const LINE_WIDTH: f32 = A4_WIDTH_PT - MARGIN_PT * 2.0 - 3.0;
const BODY_BOTTOM: f32 = A4_HEIGHT_PT - MARGIN_PT - 24.0;
pub(crate) const FOOTER_BASELINE: f32 = A4_HEIGHT_PT - MARGIN_PT - 2.0;

/// Regular text is sufficient to express each role without loading a host font.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Title,
    Heading,
    Metadata,
    Body,
}

impl Style {
    #[must_use]
    pub const fn size(self) -> f32 {
        match self {
            Self::Title => 22.0,
            Self::Heading => 14.5,
            Self::Metadata => 10.5,
            Self::Body => 12.0,
        }
    }
    const fn advance(self) -> f32 {
        self.size() * 1.48
    }
}

/// One positioned line, in points measured from the top of an A4 page.
pub struct Line {
    pub baseline_pt: f32,
    pub style: Style,
    pub text: String,
    pub(crate) shape: ShapedLine,
}

impl PartialEq for Line {
    fn eq(&self, other: &Self) -> bool {
        self.baseline_pt == other.baseline_pt
            && self.style == other.style
            && self.text == other.text
    }
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Line")
            .field("baseline_pt", &self.baseline_pt)
            .field("style", &self.style)
            .field("bytes", &self.text.len())
            .finish()
    }
}

/// A page in the same layout consumed by PDF generation and a preview surface.
#[derive(Debug, Default, PartialEq)]
pub struct Page {
    lines: Vec<Line>,
}

impl Page {
    #[must_use]
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }
}

#[derive(Debug, PartialEq)]
pub struct PageLayout {
    pages: Vec<Page>,
}

impl PageLayout {
    #[must_use]
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }
}

/// Paginates an offline document using the bundled typeface, keeping headings with one line.
/// Returns an error for inputs over the text or page limits before writing any PDF.
pub fn paginate(document: Document<'_>) -> Result<PageLayout, RenderError> {
    let shaper = Shaper::new()?;
    let mut layout = Flow {
        pages: vec![Page::default()],
        y: MARGIN_PT,
        text_bytes: 0,
        previous: None,
        blank: false,
    };
    blocks(document, &mut |style, text| {
        layout.block(&shaper, style, text)
    })?;
    Ok(PageLayout {
        pages: layout.pages,
    })
}

struct Flow {
    pages: Vec<Page>,
    y: f32,
    text_bytes: usize,
    previous: Option<Style>,
    blank: bool,
}

impl Flow {
    fn block(&mut self, shaper: &Shaper, style: Style, original: &str) -> Result<(), RenderError> {
        self.text_bytes = self.text_bytes.saturating_add(original.len());
        if self.text_bytes > MAX_TEXT_BYTES {
            return Err(RenderError::Limit);
        }
        let clean = printable(original);
        let text = clean.trim_matches('\n');
        if text.trim().is_empty() {
            return Ok(());
        }
        if self.previous.is_some_and(|before| before != style) || style == Style::Heading {
            self.y += 6.0;
        }
        let following = match style {
            Style::Title => 1.0,
            Style::Heading => 4.0,
            Style::Metadata | Style::Body => 0.0,
        };
        if following > 0.0
            && self.y + style.advance() + following * Style::Body.advance() > BODY_BOTTOM
        {
            self.new_page()?;
        }
        self.previous = Some(style);
        for raw in text.lines() {
            if raw.trim().is_empty() {
                if !self.blank {
                    self.y += style.advance() * 0.5;
                }
                self.blank = true;
                continue;
            }
            self.blank = false;
            wrap(raw, shaper, style.size(), LINE_WIDTH, |line, shape| {
                self.line(style, line, shape)
            })?;
        }
        Ok(())
    }

    fn line(&mut self, style: Style, text: &str, shape: ShapedLine) -> Result<(), RenderError> {
        if self.y + style.advance() > BODY_BOTTOM {
            self.new_page()?;
        }
        let page = self.pages.last_mut().ok_or(RenderError::Pdf)?;
        page.lines.push(Line {
            baseline_pt: self.y + style.size(),
            style,
            text: text.to_owned(),
            shape,
        });
        self.y += style.advance();
        Ok(())
    }

    fn new_page(&mut self) -> Result<(), RenderError> {
        if self.pages.len() >= MAX_PAGES {
            return Err(RenderError::Limit);
        }
        self.pages.push(Page::default());
        self.y = MARGIN_PT;
        Ok(())
    }
}

fn printable(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => result.push('\n'),
            '\t' => result.push_str("    "),
            control if control.is_control() => {}
            other => result.push(other),
        }
    }
    result
}
