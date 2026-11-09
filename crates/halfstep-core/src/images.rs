use std::{fmt, io::Cursor};

use image::{ImageFormat, ImageReader};
use serde::{Deserialize, Serialize};

use crate::{ChatError, ImageId};

/// Maximum number of images and PDFs accepted with one user message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 4;
/// Maximum encoded JPEG or PNG bytes accepted for one image.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Maximum encoded image bytes replayed in one request, separate from its text budget.
pub const MAX_CONTEXT_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Maximum width or height accepted from an encoded image header.
pub const MAX_IMAGE_DIMENSION: u32 = 8192;
/// Maximum pixel count accepted from an encoded image header.
pub const MAX_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;
/// Media type of an attached PDF, which travels with the images.
pub const PDF_MIME_TYPE: &str = "application/pdf";
/// Maximum bytes accepted for one PDF. It also fits the replay budget, which PDFs
/// share with images.
pub const MAX_PDF_BYTES: usize = 20 * 1024 * 1024;
/// Most pages accepted in one PDF: Claude's limit for a request under a 1M-token
/// context window.
pub const MAX_PDF_PAGES: u32 = 100;

/// Encoded image or PDF bytes explicitly attached by the user or replayed from local
/// history. Providers read a PDF natively, as text and page images.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    /// `image/jpeg`, `image/png` or [`PDF_MIME_TYPE`], checked against the file's
    /// header before acceptance.
    pub mime_type: String,
    /// The encoded file, never raw pixels or a filesystem path.
    pub data: Vec<u8>,
    /// What the user called it, such as a file name, shown with the message. Kept
    /// locally; providers receive only the type and bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A PDF's page count, read on the device when it was attached; `None` for an
    /// image, and for history replayed to a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
}

impl fmt::Debug for ImageInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImageInput")
            .field("mime_type", &self.mime_type)
            .field("byte_len", &self.data.len())
            .finish_non_exhaustive()
    }
}

/// A durable image reference; snapshots and journal entries contain only this metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// Identity used to load bytes from this image's conversation.
    pub id: ImageId,
    /// Validated media type of the original encoded file.
    pub mime_type: String,
    /// Width read from the encoded image header; 0 for a PDF.
    pub width: u32,
    /// Height read from the encoded image header; 0 for a PDF.
    pub height: u32,
    /// Encoded file size, independent of the text context budget.
    pub byte_len: usize,
    /// The name it was attached with, if any; see [`ImageInput::name`]. Earlier
    /// conversations have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A PDF's page count; see [`ImageInput::pages`]. Images have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
}

impl ImageAttachment {
    pub fn is_pdf(&self) -> bool {
        self.mime_type == PDF_MIME_TYPE
    }
}

/// Counts a message's images and PDFs for a note such as "2 images and 1 PDF", or
/// `None` when it has neither.
pub fn describe_attachments(attachments: &[ImageAttachment]) -> Option<String> {
    let pdfs = attachments
        .iter()
        .filter(|attachment| attachment.is_pdf())
        .count();
    let images = attachments.len() - pdfs;
    let count = |count: usize, one: &str, many: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        count => Some(format!("{count} {many}")),
    };

    match (count(images, "image", "images"), count(pdfs, "PDF", "PDFs")) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only),
        (Some(images), Some(pdfs)) => Some(format!("{images} and {pdfs}")),
    }
}

pub(crate) fn validate(images: &[ImageInput]) -> Result<Vec<ImageAttachment>, ChatError> {
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(ChatError::TooManyImages {
            maximum: MAX_IMAGES_PER_MESSAGE,
        });
    }

    let bytes = images.iter().fold(0usize, |total, image| {
        total.saturating_add(image.data.len())
    });

    if bytes > MAX_CONTEXT_IMAGE_BYTES {
        return Err(ChatError::AttachmentsTooLarge {
            bytes,
            maximum: MAX_CONTEXT_IMAGE_BYTES,
        });
    }

    images.iter().map(validate_image).collect()
}

/// Checks one image with the same rules a send applies and returns its width and height,
/// so a composer can refuse a file before it becomes a draft attachment.
pub fn inspect_image(input: &ImageInput) -> Result<(u32, u32), ChatError> {
    validate_image(input).map(|attachment| (attachment.width, attachment.height))
}

fn validate_image(input: &ImageInput) -> Result<ImageAttachment, ChatError> {
    if input.mime_type == PDF_MIME_TYPE {
        return validate_pdf(input);
    }

    if input.data.len() > MAX_IMAGE_BYTES {
        return Err(ChatError::ImageTooLarge {
            maximum: MAX_IMAGE_BYTES,
        });
    }

    let format = match input.mime_type.as_str() {
        "image/jpeg" => ImageFormat::Jpeg,
        "image/png" => ImageFormat::Png,
        _ => {
            return Err(ChatError::InvalidImage(
                "only JPEG and PNG images are supported",
            ));
        }
    };
    if image::guess_format(&input.data).ok() != Some(format) {
        return Err(ChatError::InvalidImage(
            "image type does not match its encoded header",
        ));
    }

    let (width, height) = ImageReader::with_format(Cursor::new(&input.data), format)
        .into_dimensions()
        .map_err(|_| ChatError::InvalidImage("image dimensions could not be read"))?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err(ChatError::InvalidImage(
            "image dimensions exceed the supported limits",
        ));
    }

    Ok(ImageAttachment {
        id: ImageId::new(),
        mime_type: input.mime_type.clone(),
        width,
        height,
        byte_len: input.data.len(),
        name: input.name.clone(),
        pages: None,
    })
}

/// Checks a PDF's size, header and page count. The pages are counted on the device,
/// where the platform's PDF reader can open the file.
fn validate_pdf(input: &ImageInput) -> Result<ImageAttachment, ChatError> {
    if input.data.len() > MAX_PDF_BYTES {
        return Err(ChatError::PdfTooLarge {
            maximum: MAX_PDF_BYTES,
        });
    }

    if !input.data.starts_with(b"%PDF-") {
        return Err(ChatError::InvalidPdf(
            "the file does not start with a PDF header",
        ));
    }

    let pages = match input.pages {
        Some(pages @ 1..=MAX_PDF_PAGES) => pages,
        Some(0) | None => return Err(ChatError::InvalidPdf("its pages could not be counted")),
        Some(_) => {
            return Err(ChatError::TooManyPdfPages {
                maximum: MAX_PDF_PAGES,
            });
        }
    };

    Ok(ImageAttachment {
        id: ImageId::new(),
        mime_type: PDF_MIME_TYPE.to_owned(),
        width: 0,
        height: 0,
        byte_len: input.data.len(),
        name: input.name.clone(),
        pages: Some(pages),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_reports_size_without_encoded_content() {
        let input = ImageInput {
            mime_type: "image/jpeg".into(),
            data: b"private-image-marker".to_vec(),
            name: None,
            pages: None,
        };

        let debug = format!("{input:?}");

        assert!(debug.contains("image/jpeg"));
        assert!(debug.contains("byte_len"));
        assert!(!debug.contains("private-image-marker"));
        assert!(!debug.contains("112, 114"));
    }

    #[test]
    fn inspect_reports_dimensions_and_applies_the_send_rules() {
        use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};

        let mut data = Vec::new();
        PngEncoder::new(&mut data)
            .write_image(&[0; 3 * 2 * 3], 3, 2, ColorType::Rgb8.into())
            .expect("encode fixture");
        let png = ImageInput {
            mime_type: "image/png".into(),
            data,
            name: None,
            pages: None,
        };
        let mislabeled = ImageInput {
            mime_type: "image/jpeg".into(),
            ..png.clone()
        };

        assert_eq!(inspect_image(&png).ok(), Some((3, 2)));
        assert!(matches!(
            inspect_image(&mislabeled),
            Err(ChatError::InvalidImage(_))
        ));
    }
    #[test]
    fn an_image_keeps_its_name_and_earlier_attachments_read_without_one() {
        use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};

        let mut data = Vec::new();
        PngEncoder::new(&mut data)
            .write_image(&[0; 3], 1, 1, ColorType::Rgb8.into())
            .expect("encode fixture");
        let input = ImageInput {
            mime_type: "image/png".into(),
            data,
            name: Some("diagram.png".into()),
            pages: None,
        };
        let earlier = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "mime_type": "image/png",
            "width": 1,
            "height": 1,
            "byte_len": 10
        });

        let attachment = validate_image(&input).expect("valid image");
        let earlier: ImageAttachment =
            serde_json::from_value(earlier).expect("earlier attachments still read");

        assert_eq!(attachment.name.as_deref(), Some("diagram.png"));
        assert_eq!(earlier.name, None);
    }

    #[test]
    fn a_pdf_needs_its_header_and_a_page_count_within_the_limit() {
        let pdf = |pages| ImageInput {
            mime_type: PDF_MIME_TYPE.into(),
            data: b"%PDF-1.7\n".to_vec(),
            name: Some("report.pdf".into()),
            pages,
        };
        let renamed = ImageInput {
            data: b"not a pdf".to_vec(),
            ..pdf(Some(1))
        };

        let attachment = validate_image(&pdf(Some(12))).expect("valid PDF");

        assert!(attachment.is_pdf());
        assert_eq!(attachment.pages, Some(12));
        assert_eq!((attachment.width, attachment.height), (0, 0));
        assert!(matches!(
            validate_image(&pdf(None)),
            Err(ChatError::InvalidPdf(_))
        ));
        assert!(matches!(
            validate_image(&pdf(Some(MAX_PDF_PAGES + 1))),
            Err(ChatError::TooManyPdfPages { .. })
        ));
        assert!(matches!(
            validate_image(&renamed),
            Err(ChatError::InvalidPdf(_))
        ));
    }

    #[test]
    fn attachments_are_described_by_kind() {
        let attachment = |mime_type: &str| ImageAttachment {
            id: ImageId::new(),
            mime_type: mime_type.into(),
            width: 1,
            height: 1,
            byte_len: 1,
            name: None,
            pages: None,
        };
        let image = attachment("image/png");
        let pdf = attachment(PDF_MIME_TYPE);

        assert_eq!(describe_attachments(&[]), None);
        assert_eq!(
            describe_attachments(std::slice::from_ref(&image)).as_deref(),
            Some("1 image")
        );
        assert_eq!(
            describe_attachments(&[pdf.clone(), pdf.clone()]).as_deref(),
            Some("2 PDFs")
        );
        assert_eq!(
            describe_attachments(&[image.clone(), image, pdf]).as_deref(),
            Some("2 images and 1 PDF")
        );
    }
}
