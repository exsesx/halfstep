use base64::{Engine as _, engine::general_purpose::STANDARD};
use halfstep_core::{
    BackendError, ChatRequest, FailureKind, ImageInput, PDF_MIME_TYPE, Provider, Role,
};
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

    let images: Vec<_> = request
        .messages
        .iter()
        .flat_map(|message| &message.images)
        .filter(|image| !is_pdf(image))
        .collect();
    let claude = request.selection.provider == Provider::Anthropic
        || (request.selection.provider == Provider::OpenRouter
            && request.selection.model.starts_with("anthropic/"));
    let max_count = if claude {
        if crate::context_window(&request.selection).unwrap_or(128_000) <= 200_000 {
            100
        } else {
            600
        }
    } else {
        1500
    };
    if images.len() > max_count {
        return Err(failure(
            FailureKind::InvalidRequest,
            format!(
                "This request has too many images. Keep the conversation below {max_count} images or start a new chat."
            ),
        ));
    }
    for image in &images {
        let (width, height) = halfstep_core::inspect_image(image).map_err(|_| {
            failure(
                FailureKind::InvalidRequest,
                "This image attachment is invalid or too large. Resize it and attach it again.",
            )
        })?;
        if claude {
            let max_side = if images.len() > 20 { 3000 } else { 8000 };
            if width > max_side || height > max_side {
                return Err(failure(
                    FailureKind::InvalidRequest,
                    format!(
                        "Claude accepts images up to {max_side} px per side for this request. Resize the images or start a new chat with fewer images."
                    ),
                ));
            }
        } else if matches!(
            request.selection.provider,
            Provider::OpenAi | Provider::ChatGpt
        ) && (request.selection.model.starts_with("gpt-6")
            || request.selection.model.starts_with("gpt-5.6"))
            && u64::from(width.div_ceil(32)) * u64::from(height.div_ceil(32)) > 30_000
        {
            return Err(failure(
                FailureKind::InvalidRequest,
                "This image exceeds the model's 30,000-patch limit. Resize it and attach it again.",
            ));
        }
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

/// PDFs go to providers as documents rather than images.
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

    #[test]
    fn claude_validates_dimensions_across_the_full_replayed_history() {
        let mut request = crate::responses::tests::request();
        request.selection.provider = Provider::Anthropic;
        request.selection.model = "claude-fable-5-2".into();
        let wide = ImageInput {
            data: include_bytes!("../tests/fixtures/wide.png").to_vec(),
            ..fixture()
        };
        request.messages[1].images.push(wide);
        assert!(
            validate_roles(&request)
                .unwrap_err()
                .message()
                .contains("8000")
        );

        let large = ImageInput {
            data: include_bytes!("../tests/fixtures/many-image.png").to_vec(),
            ..fixture()
        };
        request.messages[1].images = vec![large; 20];
        assert!(validate_roles(&request).is_ok());
        request.messages[3].images.push(fixture());
        assert!(
            validate_roles(&request)
                .unwrap_err()
                .message()
                .contains("3000")
        );

        request.selection.provider = Provider::OpenAi;
        assert!(validate_roles(&request).is_ok());
    }

    #[test]
    fn request_image_counts_and_openai_patch_limits_are_checked_before_encoding() {
        let mut request = crate::responses::tests::request();
        request.selection.provider = Provider::Anthropic;
        request.selection.model = "claude-fable-5-2".into();
        request.messages[1].images = vec![fixture(); 601];
        assert!(
            validate_roles(&request)
                .unwrap_err()
                .message()
                .contains("600")
        );

        request.selection.provider = Provider::OpenAi;
        request.messages[1].images = vec![fixture(); 1501];
        assert!(
            validate_roles(&request)
                .unwrap_err()
                .message()
                .contains("1500")
        );

        request.selection.model = "gpt-6-astra".into();
        request.messages[1].images = vec![ImageInput {
            data: include_bytes!("../tests/fixtures/patch-limit.png").to_vec(),
            ..fixture()
        }];
        assert!(
            validate_roles(&request)
                .unwrap_err()
                .message()
                .contains("30,000")
        );
    }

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
