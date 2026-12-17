//! Reads a PDF's page count with Core Graphics, so the composer can refuse a file
//! before it becomes a draft, and draws its pages for the card thumbnail and the
//! in-app preview. The text is never read, and nothing is written to disk.

use objc2_core_foundation::{CFData, CFRetained, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGContext, CGDataProvider, CGInterpolationQuality, CGPDFBox, CGPDFDocument, CGPDFPage,
};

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

/// One drawn PDF page: its pixels and their size.
#[derive(Clone, PartialEq, Eq)]
pub struct PdfPageImage {
    /// Four bytes a pixel, blue, green, red, then opaque alpha, row by row from the
    /// top, as GPUI draws images, so the page needs no encoding to be shown.
    pub bgra: Vec<u8>,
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
    let (width, height, scale) = thumbnail_size(&page, long_edge)?;
    let stride = width.checked_mul(4)?;
    let mut bgra = vec![0u8; stride.checked_mul(height)?];
    {
        // SAFETY: `context` is dropped at the end of this block before `bgra` is read or moved.
        let context = unsafe { crate::bitmap::bgra_context_in(&mut bgra, width, height) }?;
        let bounds = CGRect::new(
            CGPoint::new(0., 0.),
            CGSize::new(width as CGFloat, height as CGFloat),
        );

        CGContext::set_rgb_fill_color(Some(&context), 1., 1., 1., 1.);
        CGContext::fill_rect(Some(&context), bounds);
        CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
        // The transform only shrinks a page to fit, so a smaller page is enlarged here.
        let scale = scale.max(1.);
        CGContext::scale_ctm(Some(&context), scale, scale);
        let fit = CGRect::new(
            CGPoint::new(0., 0.),
            CGSize::new(width as CGFloat / scale, height as CGFloat / scale),
        );
        // The transform applies the page's own rotation and keeps its aspect ratio.
        let transform = CGPDFPage::drawing_transform(Some(&page), CGPDFBox::CropBox, fit, 0, true);
        CGContext::concat_ctm(Some(&context), transform);
        CGContext::draw_pdf_page(Some(&context), Some(&page));
    }

    let area = trim
        .then(|| content_bounds(&bgra, stride, width, height))
        .flatten()
        .unwrap_or((0, 0, width, height));
    let pixels = crop_bgra(bgra, stride, width, height, area);

    Some(PdfPageImage {
        bgra: pixels,
        width: area.2,
        height: area.3,
    })
}

/// Crops `area` out of a tightly packed BGRA buffer, returning it unchanged when the
/// whole page is kept.
fn crop_bgra(
    bgra: Vec<u8>,
    stride: usize,
    full_width: usize,
    full_height: usize,
    (left, top, width, height): (usize, usize, usize, usize),
) -> Vec<u8> {
    if left == 0 && top == 0 && width == full_width && height == full_height {
        return bgra;
    }

    let row_bytes = width * 4;
    let start = left * 4;
    let mut cropped = Vec::with_capacity(row_bytes * height);
    for row in bgra.chunks_exact(stride).skip(top).take(height) {
        cropped.extend_from_slice(&row[start..start + row_bytes]);
    }

    cropped
}

#[inline]
fn is_ink_bgra(pixel: &[u8; 4]) -> bool {
    // Pure white opaque pixels (`[255, 255, 255, 255]`) dominate document margins.
    if u32::from_ne_bytes(*pixel) == u32::MAX {
        return false;
    }

    pixel[0] < PAPER || pixel[1] < PAPER || pixel[2] < PAPER
}

/// The drawn page's non-blank area plus [`TRIM_PADDING`], as left, top, width and
/// height in pixels from the top-left corner, or `None` for a blank page.
fn content_bounds(
    bgra: &[u8],
    stride: usize,
    width: usize,
    height: usize,
) -> Option<(usize, usize, usize, usize)> {
    let row_at = |y: usize| -> &[[u8; 4]] {
        let row = &bgra[y * stride..y * stride + width * 4];
        row.as_chunks::<4>().0
    };

    let top = (0..height).find(|&y| row_at(y).iter().any(is_ink_bgra))?;
    let bottom = (top..height)
        .rev()
        .find(|&y| row_at(y).iter().any(is_ink_bgra))?;

    let mut left = width;
    let mut right = 0usize;
    for y in top..=bottom {
        let pixels = row_at(y);
        if left > 0
            && let Some(first) = pixels[..left].iter().position(is_ink_bgra)
        {
            left = first;
        }
        if right + 1 < width
            && let Some(offset) = pixels[right..].iter().rposition(is_ink_bgra)
        {
            right += offset;
        }
        if left == 0 && right + 1 == width {
            break;
        }
    }
    if left > right {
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

/// The page's visible size as shown, turned for a quarter rotation, scaled to `long_edge`,
/// and the scale from points to those pixels.
fn thumbnail_size(page: &CGPDFPage, long_edge: usize) -> Option<(usize, usize, CGFloat)> {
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

    Some((size(width), size(height), scale))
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
    fn a_page_draws_white_pixels_fitted_to_its_long_edge() {
        let page = pdf_page_image(ONE_PAGE, 1, 120, false).expect("a page");
        let blank = pdf_page_image(ONE_PAGE, 1, 120, true).expect("a blank page");

        assert_eq!(page.bgra.len(), 120 * 120 * 4);
        assert!(page.bgra.iter().all(|&channel| channel == u8::MAX));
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

    #[test]
    fn a_page_smaller_than_the_long_edge_is_enlarged_to_fill_it() {
        let pdf = with_content(b"0 g 80 80 40 40 re f");

        let page = pdf_page_image(&pdf, 1, 400, true).expect("a page");

        // 80 pixels of content and 12 of margin on each side.
        assert_eq!((page.width, page.height), (104, 104));
    }

    #[test]
    fn pixels_are_blue_green_red_alpha_from_the_top() {
        // A red box at the page's top left; PDF coordinates start at the bottom.
        let pdf = with_content(b"1 0 0 rg 0 150 50 50 re f");

        let page = pdf_page_image(&pdf, 1, 200, false).expect("a page");
        let pixel = |x: usize, y: usize| &page.bgra[(y * page.width + x) * 4..][..4];

        assert_eq!(pixel(10, 10), [0, 0, 255, 255], "red, top left");
        assert_eq!(pixel(190, 190), [255, 255, 255, 255], "paper, bottom right");
    }
}
