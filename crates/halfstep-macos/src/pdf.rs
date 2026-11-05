//! Reads a PDF's page count with Core Graphics, so the composer can refuse a file
//! before it becomes a draft, and draws its pages for the card thumbnail and the
//! in-app preview. The text is never read, and nothing is written to disk.

use objc2_core_foundation::{
    CFData, CFMutableData, CFRetained, CFString, CGFloat, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    self as graphics, CGColorSpace, CGContext, CGDataProvider, CGImageAlphaInfo,
    CGInterpolationQuality, CGPDFBox, CGPDFDocument, CGPDFPage,
};
use objc2_image_io::CGImageDestination;

/// Why a PDF's pages could not be counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfError {
    /// The bytes are not a PDF Core Graphics can open, or it has no pages.
    Unreadable,
    /// The PDF needs a password to open.
    Locked,
}

/// Counts the pages of an encoded PDF.
///
/// # Errors
/// Returns [`PdfError::Locked`] for a password-protected PDF and
/// [`PdfError::Unreadable`] for anything else that cannot be opened.
pub fn pdf_page_count(data: &[u8]) -> Result<u32, PdfError> {
    let document = open(data)?;

    match CGPDFDocument::number_of_pages(Some(&document)) {
        0 => Err(PdfError::Unreadable),
        pages => Ok(u32::try_from(pages).unwrap_or(u32::MAX)),
    }
}

/// One drawn PDF page: PNG bytes and their pixel size.
#[derive(Clone, PartialEq, Eq)]
pub struct PdfPageImage {
    pub png: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

impl std::fmt::Debug for PdfPageImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PdfPageImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A page's margin left around its content when trimmed, as a share of its long edge.
const TRIM_PADDING: f64 = 0.03;
/// A channel value at or above this reads as blank paper when trimming.
const PAPER: u8 = 245;

/// Draws page `number`, counted from 1, white behind it and fitted so its longer side
/// is `long_edge` pixels, or `None` when the page cannot be drawn. `trim` cuts the
/// blank paper around the content, keeping a narrow margin, so text reads larger.
pub fn pdf_page_image(
    data: &[u8],
    number: usize,
    long_edge: usize,
    trim: bool,
) -> Option<PdfPageImage> {
    let document = open(data).ok()?;
    let page = CGPDFDocument::page(Some(&document), number)?;
    let (width, height) = thumbnail_size(&page, long_edge)?;
    let context = rgb_context(width, height)?;
    let bounds = CGRect::new(
        CGPoint::new(0., 0.),
        CGSize::new(width as CGFloat, height as CGFloat),
    );

    CGContext::set_rgb_fill_color(Some(&context), 1., 1., 1., 1.);
    CGContext::fill_rect(Some(&context), bounds);
    CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
    // The transform applies the page's own rotation and keeps its aspect ratio.
    let transform = CGPDFPage::drawing_transform(Some(&page), CGPDFBox::CropBox, bounds, 0, true);
    CGContext::concat_ctm(Some(&context), transform);
    CGContext::draw_pdf_page(Some(&context), Some(&page));
    let mut image = graphics::CGBitmapContextCreateImage(Some(&context))?;
    let (mut width, mut height) = (width, height);

    if trim && let Some(content) = content_bounds(&context, width, height) {
        let rect = CGRect::new(
            CGPoint::new(content.0 as CGFloat, content.1 as CGFloat),
            CGSize::new(content.2 as CGFloat, content.3 as CGFloat),
        );
        image = graphics::CGImage::with_image_in_rect(Some(&image), rect)?;
        (width, height) = (content.2, content.3);
    }

    Some(PdfPageImage {
        png: encode_png(&image)?,
        width,
        height,
    })
}

/// The drawn page's non-blank area plus [`TRIM_PADDING`], as left, top, width and
/// height in pixels from the top-left corner, or `None` for a blank page.
fn content_bounds(
    context: &CGContext,
    width: usize,
    height: usize,
) -> Option<(usize, usize, usize, usize)> {
    let stride = graphics::CGBitmapContextGetBytesPerRow(Some(context));
    let pixels = graphics::CGBitmapContextGetData(Some(context)).cast::<u8>();
    if pixels.is_null() || stride < width * 4 {
        return None;
    }

    // SAFETY: The context owns a buffer of `stride` bytes for each of its `height`
    // rows, 4 bytes a pixel, and nothing draws into it while this reads.
    let rows = unsafe { std::slice::from_raw_parts(pixels, stride * height) };
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for (y, row) in rows.chunks_exact(stride).enumerate() {
        for (x, pixel) in row[..width * 4].as_chunks::<4>().0.iter().enumerate() {
            if pixel[..3].iter().any(|&channel| channel < PAPER) {
                left = left.min(x);
                right = right.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
            }
        }
    }
    if left > right || top > bottom {
        return None;
    }

    let padding = (width.max(height) as f64 * TRIM_PADDING).round() as usize;
    let (left, top) = (left.saturating_sub(padding), top.saturating_sub(padding));
    let right = (right + padding).min(width - 1);
    let bottom = (bottom + padding).min(height - 1);

    Some((left, top, right - left + 1, bottom - top + 1))
}

fn open(data: &[u8]) -> Result<CFRetained<CGPDFDocument>, PdfError> {
    let data = CFData::from_bytes(data);
    let provider = CGDataProvider::with_cf_data(Some(&data)).ok_or(PdfError::Unreadable)?;
    let document = CGPDFDocument::with_provider(Some(&provider)).ok_or(PdfError::Unreadable)?;

    if !CGPDFDocument::is_unlocked(Some(&document)) {
        return Err(PdfError::Locked);
    }

    Ok(document)
}

/// The page's visible size as shown, turned for a quarter rotation, scaled to `long_edge`.
fn thumbnail_size(page: &CGPDFPage, long_edge: usize) -> Option<(usize, usize)> {
    let crop = CGPDFPage::box_rect(Some(page), CGPDFBox::CropBox);
    let (mut width, mut height) = (crop.size.width.abs(), crop.size.height.abs());
    if CGPDFPage::rotation_angle(Some(page)).rem_euclid(180) == 90 {
        std::mem::swap(&mut width, &mut height);
    }
    if width < 1. || height < 1. {
        return None;
    }

    let scale = long_edge as CGFloat / width.max(height);
    let size = |side: CGFloat| ((side * scale).round() as usize).max(1);

    Some((size(width), size(height)))
}

fn rgb_context(width: usize, height: usize) -> Option<CFRetained<CGContext>> {
    // SAFETY: Core Graphics exports this immutable color-space name for process lifetime.
    let color_space = CGColorSpace::with_name(Some(unsafe { graphics::kCGColorSpaceSRGB }))?;

    // SAFETY: A null data pointer makes Core Graphics allocate and own the buffer.
    // The 8-bit RGB/skip-alpha layout is supported, and a zero row stride lets the
    // framework choose its required alignment. No Rust buffer is borrowed by it.
    unsafe {
        graphics::CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            0,
            Some(&color_space),
            CGImageAlphaInfo::NoneSkipLast.0,
        )
    }
}

fn encode_png(image: &graphics::CGImage) -> Option<Vec<u8>> {
    let data = CFMutableData::new(None, 0)?;
    let image_type = CFString::from_static_str("public.png");
    // SAFETY: The destination writes to retained mutable data, the image type is
    // the standard PNG UTI, and no untyped options dictionary is passed.
    let destination = unsafe { CGImageDestination::with_data(&data, &image_type, 1, None) }?;
    // SAFETY: No properties dictionary is passed with the one declared image.
    unsafe { destination.add_image(image, None) };

    // SAFETY: Exactly the declared one image has been added, and the destination
    // and its data are not accessed concurrently.
    if !unsafe { destination.finalize() } || data.is_empty() {
        return None;
    }

    Some(data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-page PDF whose cross-reference offsets Core Graphics can repair.
    const ONE_PAGE: &[u8] = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj
trailer << /Root 1 0 R >>
%%EOF
";

    /// A one-page PDF drawing `content`, with offsets Core Graphics repairs.
    fn with_content(content: &[u8]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >> endobj
4 0 obj << /Length "
            .to_vec();
        pdf.extend_from_slice(content.len().to_string().as_bytes());
        pdf.extend_from_slice(b" >> stream\n");
        pdf.extend_from_slice(content);
        pdf.extend_from_slice(b"\nendstream endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n");

        pdf
    }

    #[test]
    fn a_pdf_reports_its_pages_and_anything_else_is_unreadable() {
        assert_eq!(pdf_page_count(ONE_PAGE), Ok(1));
        assert_eq!(pdf_page_count(b"not a pdf"), Err(PdfError::Unreadable));
        assert_eq!(pdf_page_count(&[]), Err(PdfError::Unreadable));
    }

    #[test]
    fn a_page_draws_as_a_png_fitted_to_its_long_edge() {
        let page = pdf_page_image(ONE_PAGE, 1, 120, false).expect("a page");
        let blank = pdf_page_image(ONE_PAGE, 1, 120, true).expect("a blank page");

        assert!(page.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!((page.width, page.height), (120, 120));
        assert_eq!((blank.width, blank.height), (120, 120), "nothing to trim");
        assert_eq!(pdf_page_image(ONE_PAGE, 2, 120, false), None);
        assert_eq!(pdf_page_image(b"not a pdf", 1, 120, false), None);
    }

    #[test]
    fn trimming_keeps_the_content_and_a_narrow_margin() {
        // A black box in the middle of a 200 by 200 page.
        let pdf = with_content(b"0 g 80 80 40 40 re f");

        let page = pdf_page_image(&pdf, 1, 200, true).expect("a page");

        // 40 pixels of content and 6 of margin on each side.
        assert_eq!((page.width, page.height), (52, 52));
    }
}
