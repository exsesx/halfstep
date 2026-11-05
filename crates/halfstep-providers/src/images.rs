use base64::{Engine as _, engine::general_purpose::STANDARD};
use halfstep_core::{BackendError, ChatRequest, FailureKind, ImageInput, PDF_MIME_TYPE, Role};
use rig_core::message::{
    Document, DocumentData, DocumentMediaType, DocumentSourceKind, Image, ImageMediaType, MimeType,
    UserContent,
};
use serde_json::{Value, json};

use crate::failure;

pub(crate) fn validate_roles(request: &ChatRequest) -> Result<(), BackendError> {
    if request
        .messages
        .iter()
        .any(|message| message.role != Role::User && !message.images.is_empty())
    {
        return Err(failure(
            FailureKind::InvalidRequest,
            "Image and PDF attachments are supported only on user messages.",
        ));
    }

    Ok(())
}

fn media_type(image: &ImageInput) -> Result<ImageMediaType, BackendError> {
    if image.data.is_empty() {
        return Err(failure(
            FailureKind::InvalidRequest,
            "The image attachment is empty. Attach it again.",
        ));
    }

    match image.mime_type.as_str() {
        "image/jpeg" => Ok(ImageMediaType::JPEG),
        "image/png" => Ok(ImageMediaType::PNG),
        _ => Err(failure(
            FailureKind::InvalidRequest,
            "Use a JPEG or PNG image attachment.",
        )),
    }
}

/// Whether an attachment is a PDF, which goes as a document rather than an image.
pub(crate) fn is_pdf(attachment: &ImageInput) -> bool {
    attachment.mime_type == PDF_MIME_TYPE
}

/// A PDF's base64 bytes. Its name stays local, as an image's does.
fn pdf_base64(pdf: &ImageInput) -> Result<String, BackendError> {
    if pdf.data.is_empty() {
        return Err(failure(
            FailureKind::InvalidRequest,
            "The PDF attachment is empty. Attach it again.",
        ));
    }

    Ok(STANDARD.encode(&pdf.data))
}

/// One attachment as Rig content: an image, or a PDF document the model reads natively.
pub(crate) fn rig_content(attachment: &ImageInput) -> Result<UserContent, BackendError> {
    if !is_pdf(attachment) {
        return rig_image(attachment).map(UserContent::Image);
    }

    Ok(UserContent::Document(Document {
        data: DocumentData::File(DocumentSourceKind::Base64(pdf_base64(attachment)?)),
        media_type: Some(DocumentMediaType::PDF),
        additional_params: None,
    }))
}

/// One attachment as a Responses input part. OpenAI requires a file name with file
/// data, so a PDF goes under a generic one.
pub(crate) fn responses_part(attachment: &ImageInput) -> Result<Value, BackendError> {
    if !is_pdf(attachment) {
        return Ok(json!({"type": "input_image", "image_url": data_url(attachment)?}));
    }

    Ok(json!({
        "type": "input_file",
        "filename": "document.pdf",
        "file_data": format!("data:{PDF_MIME_TYPE};base64,{}", pdf_base64(attachment)?),
    }))
}

pub(crate) fn data_url(image: &ImageInput) -> Result<String, BackendError> {
    let media_type = media_type(image)?;

    Ok(format!(
        "data:{};base64,{}",
        media_type.to_mime_type(),
        STANDARD.encode(&image.data)
    ))
}

pub(crate) fn rig_image(image: &ImageInput) -> Result<Image, BackendError> {
    let media_type = media_type(image)?;

    Ok(Image {
        data: DocumentSourceKind::Base64(STANDARD.encode(&image.data)),
        media_type: Some(media_type),
        ..Image::default()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture() -> ImageInput {
        ImageInput {
            mime_type: "image/png".into(),
            data: include_bytes!("../tests/fixtures/pixel.png").to_vec(),
            name: None,
            pages: None,
        }
    }

    #[test]
    fn unsupported_or_empty_images_fail_without_echoing_input() {
        let unsupported = ImageInput {
            mime_type: "private-mime-marker".into(),
            data: b"private-image-marker".to_vec(),
            name: None,
            pages: None,
        };
        let error = data_url(&unsupported).expect_err("unsupported type");
        assert_eq!(error.kind(), FailureKind::InvalidRequest);
        assert!(!format!("{error} {error:?}").contains("private-"));

        let mut empty = fixture();
        empty.data.clear();
        assert!(data_url(&empty).is_err());
        assert!(rig_image(&empty).is_err());
    }

    pub(crate) fn pdf_fixture() -> ImageInput {
        ImageInput {
            mime_type: PDF_MIME_TYPE.into(),
            data: b"%PDF-1.7\nprivate-pdf-marker".to_vec(),
            name: Some("private-name-marker.pdf".into()),
            pages: Some(1),
        }
    }

    #[test]
    fn a_pdf_goes_as_a_file_without_its_name() {
        let pdf = pdf_fixture();
        let encoded = STANDARD.encode(&pdf.data);

        let part = responses_part(&pdf).unwrap();
        let UserContent::Document(document) = rig_content(&pdf).unwrap() else {
            panic!("a PDF is a document");
        };

        assert_eq!(part["type"], "input_file");
        assert_eq!(part["filename"], "document.pdf");
        assert_eq!(
            part["file_data"],
            format!("data:application/pdf;base64,{encoded}")
        );
        assert_eq!(document.media_type, Some(DocumentMediaType::PDF));
        assert_eq!(
            document.data,
            DocumentData::File(DocumentSourceKind::Base64(encoded))
        );
        assert!(!part.to_string().contains("private-name-marker"));
    }
}
