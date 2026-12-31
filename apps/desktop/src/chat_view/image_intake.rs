//! Turns dropped, pasted and picked files into draft images, PDFs or text, accepting
//! exactly what a send accepts (PNG and JPEG within the core limits, PDFs whose pages
//! can be counted, and UTF-8 text of any format: plain, Markdown, JSON, CSV, source
//! code and so on).

use std::{fs::File, io::Read, path::Path};

use gpui_kit::{Image, ImageFormat};
use halfstep_core::{
    ChatError, ImageInput, MAX_IMAGE_BYTES, MAX_IMAGES_PER_MESSAGE, MAX_PDF_BYTES, MAX_PDF_PAGES,
    MAX_TEXT_ATTACHMENT_BYTES, PDF_MIME_TYPE,
};
use halfstep_macos::PdfError;

/// Pixels on the long edge of a card's picture, sharp at twice the card size.
const THUMBNAIL_EDGE: usize = 240;

/// The leading bytes read to tell an image or a text file from everything else.
const SNIFF_BYTES: usize = 8 * 1024;

/// Image kinds people drop that the providers would accept but core does not yet.
/// SVG is left out: it is text, and attaches as its source.
const OTHER_IMAGE_EXTENSIONS: &[&str] = &[
    "avif", "bmp", "gif", "heic", "heif", "ico", "tif", "tiff", "webp",
];

/// What one dropped, pasted or picked item turned out to be.
#[derive(Debug)]
pub(super) enum Intake {
    Image(ImageIntake),
    Text(TextIntake),
}

/// An image or a PDF the composer turns into a draft card. A PDF has no width or
/// height; its input carries its page count.
#[derive(Debug)]
pub(super) struct ImageIntake {
    pub label: String,
    pub input: ImageInput,
    pub width: u32,
    pub height: u32,
    /// The card's picture: the image made small, or a PDF's first page, when it
    /// could be drawn.
    pub thumbnail: Option<Thumbnail>,
}

/// A card's picture as pixels, made off the main thread, so the card neither decodes
/// the whole image nor keeps it in GPUI's caches.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Thumbnail {
    /// Blue, green, red and alpha bytes, row by row from the top.
    pub bgra: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

impl std::fmt::Debug for Thumbnail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Thumbnail")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A PNG or JPEG image scaled to fit [`THUMBNAIL_EDGE`], or `None` when it cannot be
/// decoded. Decodes the whole image; run it off the main thread.
pub(super) fn thumbnail(data: &[u8], mime_type: &str) -> Option<Thumbnail> {
    let format = match mime_type {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        _ => return None,
    };
    let decoded = image::load_from_memory_with_format(data, format).ok()?;
    let edge = u32::try_from(THUMBNAIL_EDGE).unwrap_or(u32::MAX);
    let fitted = if decoded.width().max(decoded.height()) > edge {
        decoded.thumbnail(edge, edge)
    } else {
        decoded
    };
    let mut pixels = fitted.into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }

    Some(Thumbnail {
        width: pixels.width() as usize,
        height: pixels.height() as usize,
        bgra: pixels.into_raw(),
    })
}

/// A text file; the composer inlines it or attaches it, by its length.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TextIntake {
    pub name: String,
    pub text: String,
}

/// Why one item was not attached; the text names it, since several may fail at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Rejection {
    NotSupported(String),
    UnsupportedImage(String),
    TooLarge(String),
    TextTooLarge(String),
    PdfTooLarge(String),
    TooManyPages(String),
    PdfLocked(String),
    UnreadablePdf(String),
    Empty(String),
    Unreadable(String),
    /// Items left out because the message already holds the most images it can carry.
    Overflow(usize),
}

impl Rejection {
    pub fn message(&self) -> String {
        match self {
            Self::NotSupported(name) => format!("{name} isn't an image, a PDF or a text file."),
            Self::UnsupportedImage(name) => {
                format!("{name}: only PNG and JPEG images are supported for now.")
            }
            Self::TooLarge(name) => format!(
                "{name} is larger than {} MB.",
                MAX_IMAGE_BYTES / (1024 * 1024)
            ),
            Self::TextTooLarge(name) => format!(
                "{name} is larger than {} KB of text.",
                MAX_TEXT_ATTACHMENT_BYTES / 1024
            ),
            Self::PdfTooLarge(name) => format!(
                "{name} is larger than {} MB.",
                MAX_PDF_BYTES / (1024 * 1024)
            ),
            Self::TooManyPages(name) => {
                format!("{name} has more than {MAX_PDF_PAGES} pages.")
            }
            Self::PdfLocked(name) => format!("{name} is password protected."),
            Self::UnreadablePdf(name) => format!("{name} couldn't be read as a PDF."),
            Self::Empty(name) => format!("{name} is empty."),
            Self::Unreadable(name) => format!("{name} couldn't be read as an image."),
            Self::Overflow(count) => format!(
                "A message holds up to {MAX_IMAGES_PER_MESSAGE} images and PDFs, so {count} {} left out.",
                if *count == 1 { "was" } else { "were" }
            ),
        }
    }
}

/// One notification body for every rejection of a single drop, paste or pick.
pub(super) fn summary(rejections: &[Rejection]) -> Option<String> {
    const SHOWN: usize = 3;

    if rejections.is_empty() {
        return None;
    }

    let mut lines: Vec<String> = rejections
        .iter()
        .take(SHOWN)
        .map(Rejection::message)
        .collect();
    if rejections.len() > SHOWN {
        lines.push(format!("…and {} more.", rejections.len() - SHOWN));
    }

    Some(lines.join("\n"))
}

/// Reads one file the user dropped, pasted or picked. Blocking; run it off the main thread.
pub(super) fn read_file(path: &Path) -> Result<Intake, Rejection> {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let unsupported_by_name = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            OTHER_IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        });

    let mut file = File::open(path).map_err(|_| Rejection::Unreadable(name.clone()))?;
    let metadata = file
        .metadata()
        .map_err(|_| Rejection::Unreadable(name.clone()))?;
    if !metadata.is_file() {
        return Err(Rejection::NotSupported(name));
    }

    // Classify from the header first, so a large video says "not supported", not "too large".
    let mut data = Vec::with_capacity(SNIFF_BYTES);
    (&mut file)
        .take(SNIFF_BYTES as u64)
        .read_to_end(&mut data)
        .map_err(|_| Rejection::Unreadable(name.clone()))?;

    if data.starts_with(PDF_HEADER) {
        if metadata.len() > MAX_PDF_BYTES as u64 {
            return Err(Rejection::PdfTooLarge(name));
        }
        file.read_to_end(&mut data)
            .map_err(|_| Rejection::Unreadable(name.clone()))?;

        return read_pdf(name, data).map(Intake::Image);
    }

    if let Some(mime_type) = sniff(&data) {
        if metadata.len() > MAX_IMAGE_BYTES as u64 {
            return Err(Rejection::TooLarge(name));
        }
        file.read_to_end(&mut data)
            .map_err(|_| Rejection::Unreadable(name.clone()))?;

        return accept(name, mime_type, data).map(Intake::Image);
    }

    if unsupported_by_name || !looks_like_text(&data) {
        return Err(if unsupported_by_name {
            Rejection::UnsupportedImage(name)
        } else {
            Rejection::NotSupported(name)
        });
    }
    if metadata.len() > MAX_TEXT_ATTACHMENT_BYTES as u64 {
        return Err(Rejection::TextTooLarge(name));
    }
    file.read_to_end(&mut data)
        .map_err(|_| Rejection::Unreadable(name.clone()))?;

    read_text(name, data).map(Intake::Text)
}

/// Accepts a PDF whose pages Core Graphics can count, within the core's page limit.
fn read_pdf(name: String, data: Vec<u8>) -> Result<ImageIntake, Rejection> {
    let pages = halfstep_macos::pdf_page_count(&data).map_err(|error| match error {
        PdfError::Locked => Rejection::PdfLocked(name.clone()),
        PdfError::Unreadable => Rejection::UnreadablePdf(name.clone()),
    })?;
    if pages > MAX_PDF_PAGES {
        return Err(Rejection::TooManyPages(name));
    }

    let input = ImageInput {
        mime_type: PDF_MIME_TYPE.to_owned(),
        data,
        name: Some(name.clone()),
        pages: Some(pages),
    };
    halfstep_core::inspect_image(&input).map_err(|_| Rejection::UnreadablePdf(name.clone()))?;
    let thumbnail =
        halfstep_macos::pdf_page_image(&input.data, 1, THUMBNAIL_EDGE, false).map(|page| {
            Thumbnail {
                bgra: page.bgra,
                width: page.width,
                height: page.height,
            }
        });

    Ok(ImageIntake {
        label: name,
        input,
        width: 0,
        height: 0,
        thumbnail,
    })
}

/// Accepts a file's bytes as text when they are UTF-8 without NUL bytes.
fn read_text(name: String, data: Vec<u8>) -> Result<TextIntake, Rejection> {
    if data.contains(&0) {
        return Err(Rejection::NotSupported(name));
    }
    let Ok(mut text) = String::from_utf8(data) else {
        return Err(Rejection::NotSupported(name));
    };
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    if text.trim().is_empty() {
        return Err(Rejection::Empty(name));
    }

    Ok(TextIntake { name, text })
}

/// Whether a file's first bytes read as text: UTF-8 with no NUL, allowing a
/// character cut off at the end of the sample.
fn looks_like_text(header: &[u8]) -> bool {
    if header.contains(&0) {
        return false;
    }

    match std::str::from_utf8(header) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    }
}

/// Accepts an image the clipboard holds as encoded bytes.
pub(super) fn from_clipboard(image: &Image) -> Result<Intake, Rejection> {
    image_from_clipboard(image).map(Intake::Image)
}

fn image_from_clipboard(image: &Image) -> Result<ImageIntake, Rejection> {
    const NAME: &str = "The pasted image";

    let mime_type = match image.format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        _ => return Err(Rejection::UnsupportedImage(NAME.to_owned())),
    };
    if image.bytes.len() > MAX_IMAGE_BYTES {
        return Err(Rejection::TooLarge(NAME.to_owned()));
    }

    // A pasted picture has no name of its own; it need not be a screenshot.
    accept("Image".to_owned(), mime_type, image.bytes.clone())
}

fn accept(label: String, mime_type: &str, data: Vec<u8>) -> Result<ImageIntake, Rejection> {
    let input = ImageInput {
        mime_type: mime_type.to_owned(),
        data,
        name: Some(label.clone()),
        pages: None,
    };
    let (width, height) = halfstep_core::inspect_image(&input).map_err(|error| match error {
        ChatError::ImageTooLarge { .. } => Rejection::TooLarge(label.clone()),
        _ => Rejection::Unreadable(label.clone()),
    })?;
    let thumbnail = thumbnail(&input.data, mime_type);

    Ok(ImageIntake {
        label,
        input,
        width,
        height,
        thumbnail,
    })
}

const PDF_HEADER: &[u8] = b"%PDF-";

fn sniff(header: &[u8]) -> Option<&'static str> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG: &[u8] = &[0xff, 0xd8, 0xff];

    if header.starts_with(PNG) {
        Some("image/png")
    } else if header.starts_with(JPEG) {
        Some("image/jpeg")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const FIXTURE_PNG: &[u8] = include_bytes!("../../tests/fixtures/image_context.png");

    #[test]
    fn a_card_picture_fits_the_thumbnail_edge_without_growing() {
        let png = |width, height| {
            let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]));
            let mut encoded = std::io::Cursor::new(Vec::new());
            pixels
                .write_to(&mut encoded, image::ImageFormat::Png)
                .expect("encode fixture");

            encoded.into_inner()
        };

        let large = thumbnail(&png(600, 300), "image/png").expect("a picture");
        let small = thumbnail(&png(20, 10), "image/png").expect("a picture");

        assert_eq!((large.width, large.height), (240, 120));
        assert_eq!(large.bgra.len(), 240 * 120 * 4);
        assert_eq!(
            &large.bgra[..4],
            [0, 0, 255, 255],
            "blue, green, red, alpha"
        );
        assert_eq!((small.width, small.height), (20, 10), "small images stay");
        assert!(thumbnail(b"not an image", "image/png").is_none());
    }

    struct TempDir(PathBuf);

    fn image(intake: Result<Intake, Rejection>) -> Result<ImageIntake, Rejection> {
        match intake? {
            Intake::Image(image) => Ok(image),
            Intake::Text(text) => panic!("expected an image, got text {}", text.name),
        }
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("halfstep-intake-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&path).expect("create temp dir");

            Self(path)
        }

        fn file(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, data).expect("write fixture");

            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_png_file_becomes_a_draft_named_after_the_file() {
        let dir = TempDir::new("png");
        let path = dir.file("diagram.png", FIXTURE_PNG);

        let intake = image(read_file(&path)).expect("accepted");

        assert_eq!(intake.label, "diagram.png");
        assert_eq!(intake.input.mime_type, "image/png");
        assert!(intake.width > 0 && intake.height > 0);
    }

    #[test]
    fn the_header_decides_the_type_not_the_extension() {
        let dir = TempDir::new("header");
        let renamed = dir.file("renamed.jpg", FIXTURE_PNG);
        let binary = dir.file("notes.png", b"\0\x01binary, not an image");

        assert_eq!(
            image(read_file(&renamed))
                .map(|intake| intake.input.mime_type)
                .ok(),
            Some("image/png".to_owned())
        );
        assert_eq!(
            read_file(&binary).unwrap_err(),
            Rejection::NotSupported("notes.png".into())
        );
    }

    #[test]
    fn a_pdf_becomes_a_draft_with_its_page_count() {
        const ONE_PAGE: &[u8] = b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj
trailer << /Root 1 0 R >>
%%EOF
";
        let dir = TempDir::new("pdf");

        let intake = image(read_file(&dir.file("report.pdf", ONE_PAGE))).expect("a PDF");

        assert_eq!(intake.label, "report.pdf");
        assert_eq!(intake.input.mime_type, PDF_MIME_TYPE);
        assert_eq!(intake.input.pages, Some(1));
        assert!(intake.thumbnail.is_some());
    }

    #[test]
    fn rejected_files_are_named_with_the_reason() {
        let dir = TempDir::new("rejected");
        let mut huge = FIXTURE_PNG.to_vec();
        huge.resize(MAX_IMAGE_BYTES + 1, 0);
        let folder = dir.0.join("folder");
        std::fs::create_dir_all(&folder).expect("create folder");

        for (path, rejection) in [
            (
                dir.file("report.pdf", b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj\0"),
                Rejection::UnreadablePdf("report.pdf".into()),
            ),
            (
                dir.file("archive.zip", b"PK\x03\x04\0\0"),
                Rejection::NotSupported("archive.zip".into()),
            ),
            (
                dir.file("photo.HEIC", b"\0\0\0\x18ftypheic"),
                Rejection::UnsupportedImage("photo.HEIC".into()),
            ),
            (folder, Rejection::NotSupported("folder".into())),
            (
                dir.file("huge.png", &huge),
                Rejection::TooLarge("huge.png".into()),
            ),
            (
                dir.file("broken.png", &FIXTURE_PNG[..24]),
                Rejection::Unreadable("broken.png".into()),
            ),
        ] {
            assert_eq!(read_file(&path).unwrap_err(), rejection, "{path:?}");
        }
    }

    #[test]
    fn clipboard_images_accept_png_and_refuse_other_formats() {
        let png = Image::from_bytes(ImageFormat::Png, FIXTURE_PNG.to_vec());
        let tiff = Image::from_bytes(ImageFormat::Tiff, b"II*\0".to_vec());

        assert_eq!(
            image(from_clipboard(&png)).map(|intake| intake.label).ok(),
            Some("Image".to_owned())
        );
        assert_eq!(
            from_clipboard(&tiff).unwrap_err(),
            Rejection::UnsupportedImage("The pasted image".into())
        );
    }

    #[test]
    fn the_summary_lists_three_reasons_and_counts_the_rest() {
        let rejections = vec![
            Rejection::NotSupported("a.zip".into()),
            Rejection::NotSupported("b.zip".into()),
            Rejection::NotSupported("c.zip".into()),
            Rejection::Overflow(2),
        ];

        let text = summary(&rejections).expect("some");

        assert_eq!(text.lines().count(), 4);
        assert!(text.ends_with("…and 1 more."));
        assert_eq!(summary(&[]), None);
        assert_eq!(
            Rejection::Overflow(1).message(),
            format!(
                "A message holds up to {MAX_IMAGES_PER_MESSAGE} images and PDFs, so 1 was left out."
            )
        );
    }

    #[test]
    fn text_files_of_any_format_are_read_as_text() {
        let dir = TempDir::new("text");
        let files = [
            ("notes.md", "# Notes\n"),
            ("data.json", "{\"a\": 1}"),
            ("table.csv", "a,b\n1,2\n"),
            ("Makefile", "all:\n\ttrue\n"),
            ("icon.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
        ];

        for (name, contents) in files {
            let path = dir.file(name, contents.as_bytes());

            match read_file(&path) {
                Ok(Intake::Text(text)) => {
                    assert_eq!(text.name, name);
                    assert_eq!(text.text, contents);
                }
                other => panic!("{name}: {other:?}"),
            }
        }
    }

    #[test]
    fn text_drops_its_byte_order_mark_and_refuses_empty_or_oversized_files() {
        let dir = TempDir::new("text-edges");
        let bom = dir.file("bom.txt", "\u{feff}hello".as_bytes());
        let blank = dir.file("blank.txt", b" \n\n");
        let large = dir.file("large.log", &vec![b'a'; MAX_TEXT_ATTACHMENT_BYTES + 1]);
        let latin1 = dir.file("latin1.txt", b"caf\xe9 au lait");

        assert!(matches!(read_file(&bom), Ok(Intake::Text(text)) if text.text == "hello"));
        assert_eq!(
            read_file(&blank).unwrap_err(),
            Rejection::Empty("blank.txt".into())
        );
        assert_eq!(
            read_file(&large).unwrap_err(),
            Rejection::TextTooLarge("large.log".into())
        );
        assert_eq!(
            read_file(&latin1).unwrap_err(),
            Rejection::NotSupported("latin1.txt".into())
        );
    }

    #[test]
    fn a_character_cut_at_the_sample_edge_still_reads_as_text() {
        let mut data = "a".repeat(SNIFF_BYTES - 1).into_bytes();
        data.extend("é".as_bytes());

        assert!(looks_like_text(&data[..SNIFF_BYTES]));
        assert!(!looks_like_text(b"ok\xff"));
    }
}
