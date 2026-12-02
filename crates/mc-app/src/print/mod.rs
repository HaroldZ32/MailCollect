//! In-app raster preview of the print API's PDF, one page at a time.

use std::sync::Arc;

use hayro::{
    PixmapSettings, RenderCache, RenderSettings, hayro_interpret::InterpreterSettings,
    hayro_syntax::Pdf, render,
};
use iced::widget::image::Handle;

const MAX_PDF_BYTES: usize = 64 * 1024 * 1024;
const SCALE: f32 = 1.4;

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("预览文件超过页数或体积上限")]
    Limit,
    #[error("服务端未返回可读的 PDF 页面")]
    Invalid,
}

#[derive(Clone)]
pub struct Raster {
    pub handle: Handle,
    pub pages: usize,
}

/// Parses only locally generated PDF bytes. Iced receives decoded pixels; it
/// never hands the document to the desktop PDF application or a web view.
pub fn page(bytes: Arc<Vec<u8>>, index: usize) -> Result<Raster, PreviewError> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(PreviewError::Limit);
    }
    let pdf = Pdf::new(bytes).map_err(|_| PreviewError::Invalid)?;
    let pages = pdf.pages().len();
    if pages == 0 || pages > 200 {
        return Err(PreviewError::Limit);
    }
    let page = pdf.pages().get(index).ok_or(PreviewError::Invalid)?;
    let (width, height) = page.render_dimensions();
    if (width - 595.276).abs() > 1.0 || (height - 841.89).abs() > 1.0 {
        return Err(PreviewError::Invalid);
    }
    let settings = PixmapSettings {
        x_scale: SCALE,
        y_scale: SCALE,
        bg_color: hayro::vello_cpu::color::palette::css::WHITE,
    };
    let pixels = render(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &settings,
    );
    if pixels.width() == 0 || pixels.height() == 0 {
        return Err(PreviewError::Invalid);
    }
    Ok(Raster {
        handle: Handle::from_rgba(
            u32::from(pixels.width()),
            u32::from(pixels.height()),
            pixels.data_as_u8_slice().to_vec(),
        ),
        pages,
    })
}
