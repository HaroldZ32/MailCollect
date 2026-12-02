use std::sync::LazyLock;

use harfrust::{Buffer, Direction, Font, ShapeOptions, ShaperFont};
use krilla::text::{GlyphId, KrillaGlyph};
use skrifa::{
    FontRef, MetadataProvider,
    instance::{LocationRef, Size},
};
use unicode_bidi::ParagraphBidiInfo;
use unicode_segmentation::UnicodeSegmentation;

use crate::{FONT, RenderError};

static OPEN_TYPE: LazyLock<Option<Font>> = LazyLock::new(|| Font::new(FONT, 0));

/// One shaper and metrics view over the same bundled CFF face used by the PDF writer.
pub(crate) struct Shaper {
    shape: ShaperFont<'static, 'static>,
    face: FontRef<'static>,
    em: f32,
}

impl Shaper {
    pub(crate) fn new() -> Result<Self, RenderError> {
        let shape = ShaperFont::new(OPEN_TYPE.as_ref().ok_or(RenderError::Font)?);
        let face = FontRef::from_index(FONT, 0).map_err(|_| RenderError::Font)?;
        let em = f32::from(
            face.metrics(Size::unscaled(), LocationRef::default())
                .units_per_em,
        );
        if em == 0.0 {
            return Err(RenderError::Font);
        }
        Ok(Self { shape, face, em })
    }

    pub(crate) fn measure(&self, size: f32) -> impl Fn(&str) -> f32 + '_ {
        let cmap = self.face.charmap();
        let metrics = self
            .face
            .glyph_metrics(Size::unscaled(), LocationRef::default());
        let scale = size / self.em;
        move |text| {
            text.chars()
                .map(|character| {
                    let glyph = cmap.map(character).unwrap_or(skrifa::GlyphId::NOTDEF);
                    metrics
                        .advance_width(glyph)
                        .map_or(size, |width| width * scale)
                })
                .sum()
        }
    }

    pub(crate) fn line(&self, text: &str) -> Result<ShapedLine, RenderError> {
        if text.is_empty() {
            return Ok(ShapedLine::default());
        }
        let bidi = ParagraphBidiInfo::new(text, None);
        let (levels, runs) = bidi.visual_runs(0..text.len());
        let mut buffer = Buffer::new();
        let mut shaped = ShapedLine::default();
        for run in runs {
            let source = text.get(run.clone()).ok_or(RenderError::Pdf)?;
            let level = levels.get(run.start).ok_or(RenderError::Pdf)?;
            buffer.clear();
            buffer.push_str(source);
            buffer.set_direction(if level.is_rtl() {
                Direction::RightToLeft
            } else {
                Direction::LeftToRight
            });
            buffer.guess_segment_properties();
            harfrust::shape(&self.shape, &mut buffer, ShapeOptions::new())
                .map_err(|_| RenderError::Pdf)?;
            if !buffer.allocation_successful() {
                return Err(RenderError::Limit);
            }

            // Cluster offsets are source UTF-8 offsets. Sort distinct starts to
            // obtain logical ranges without depending on visual glyph order.
            let infos = buffer.glyph_infos();
            let mut starts: Vec<_> = infos.iter().map(|glyph| glyph.cluster as usize).collect();
            starts.sort_unstable();
            starts.dedup();
            starts.push(source.len());
            for (info, position) in infos.iter().zip(buffer.glyph_positions()) {
                let start = info.cluster as usize;
                let end = *starts
                    .get(starts.partition_point(|&candidate| candidate <= start))
                    .ok_or(RenderError::Pdf)?;
                if source.get(start..end).is_none_or(str::is_empty) {
                    return Err(RenderError::Pdf);
                }
                let advance = position.x_advance as f32 / self.em;
                shaped.glyphs.push(KrillaGlyph::new(
                    GlyphId::new(info.glyph_id),
                    advance,
                    position.x_offset as f32 / self.em,
                    position.y_offset as f32 / self.em,
                    0.0,
                    run.start + start..run.start + end,
                    None,
                ));
                shaped.advance_em += advance;
            }
        }
        Ok(shaped)
    }
}

#[derive(Default)]
pub(crate) struct ShapedLine {
    pub(crate) glyphs: Vec<KrillaGlyph>,
    advance_em: f32,
}

impl ShapedLine {
    pub(crate) fn width(&self, size: f32) -> f32 {
        self.advance_em * size
    }
}

pub(crate) fn wrap(
    text: &str,
    shaper: &Shaper,
    size: f32,
    width: f32,
    mut emit: impl FnMut(&str, ShapedLine) -> Result<(), RenderError>,
) -> Result<(), RenderError> {
    const MAX_LINE_BYTES: usize = 4096;
    let measure = shaper.measure(size);
    let opportunities = unicode_linebreak::linebreaks(text)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let mut start = 0;
    while let Some(remaining) = text.get(start..).filter(|text| !text.is_empty()) {
        let mut boundaries = Vec::new();
        let mut measured = 0.0;
        for (offset, cluster) in remaining.grapheme_indices(true) {
            if cluster.len() > MAX_LINE_BYTES {
                return Err(RenderError::Limit);
            }
            let end = start + offset + cluster.len();
            let advance = measure(cluster);
            if !boundaries.is_empty()
                && (measured + advance > width || end - start > MAX_LINE_BYTES)
            {
                break;
            }
            measured += advance;
            boundaries.push(end);
        }
        let last = boundaries.len().checked_sub(1).ok_or(RenderError::Pdf)?;
        let preferred = |points: &[usize]| {
            points
                .iter()
                .rposition(|point| opportunities.binary_search(point).is_ok())
        };
        let mut index = if boundaries[last] == text.len() {
            last
        } else {
            preferred(&boundaries).unwrap_or(last)
        };
        let cut = loop {
            let end = boundaries[index];
            let line = text.get(start..end).ok_or(RenderError::Pdf)?.trim_end();
            let shape = shaper.line(line)?;
            if shape.width(size) <= width {
                if !line.is_empty() {
                    emit(line, shape)?;
                }
                break end;
            }
            // Correct contextual advance changes with the actual GPOS positions
            // while retaining both line-break and grapheme boundaries.
            index = preferred(&boundaries[..index])
                .or_else(|| index.checked_sub(1))
                .ok_or(RenderError::Limit)?;
        };
        let rest = text
            .get(cut..)
            .ok_or(RenderError::Pdf)?
            .trim_start_matches(' ');
        start = text.len() - rest.len();
    }
    Ok(())
}
