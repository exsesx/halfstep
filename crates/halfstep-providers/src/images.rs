use base64::{Engine as _, engine::general_purpose::STANDARD};
use halfstep_core::{
    BackendError, ChatRequest, FailureKind, ImageInput, PDF_MIME_TYPE, Provider, Role,
};
use rig_core::message::{
    DocumentContent, DocumentData, DocumentMediaType, DocumentSourceKind, Image, ImageMediaType,
    MimeType, UserContent,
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

/// Encodes `bytes` to base64 with a small bounded process cache so follow-up turns in
/// a conversation with large PDFs or screenshots do not re-encode the same attachment.
fn cached_base64(bytes: &[u8]) -> String {
    use std::collections::VecDeque;
    use std::sync::{Mutex, OnceLock};

    const MAX_ENTRIES: usize = 8;
    const MAX_CACHED_BYTES: usize = 16 * 1024 * 1024;
    const MIN_CACHEABLE_BYTES: usize = 16 * 1024;

    if bytes.len() < MIN_CACHEABLE_BYTES || bytes.len() > MAX_CACHED_BYTES {
        return STANDARD.encode(bytes);
    }

    type CacheKey = (u64, u64, usize);
    type CacheState = (VecDeque<(CacheKey, String)>, usize);

    let key = attachment_fingerprint(bytes);
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new((VecDeque::with_capacity(MAX_ENTRIES), 0)));

    if let Ok(guard) = cache.lock()
        && let Some((_, encoded)) = guard.0.iter().find(|(entry_key, _)| *entry_key == key)
    {
        return encoded.clone();
    }

    let encoded = STANDARD.encode(bytes);
    if let Ok(mut guard) = cache.lock()
        && !guard.0.iter().any(|(entry_key, _)| *entry_key == key)
    {
        let encoded_len = encoded.len();
        while guard.0.len() >= MAX_ENTRIES
            || (guard.1 + encoded_len > MAX_CACHED_BYTES && !guard.0.is_empty())
        {
            if let Some((_, evicted)) = guard.0.pop_front() {
                guard.1 = guard.1.saturating_sub(evicted.len());
            }
        }
        if guard.1 + encoded_len <= MAX_CACHED_BYTES {
            guard.1 += encoded_len;
            guard.0.push_back((key, encoded.clone()));
        }
    }

    encoded
}

/// 128-bit fingerprint over `(len, bytes)` using two independent mixing polynomials.
fn attachment_fingerprint(bytes: &[u8]) -> (u64, u64, usize) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x9e37_79b9_7f4a_7c15;
    for chunk in bytes.chunks(8) {
        let mut word = 0u64;
        for (shift, &byte) in chunk.iter().enumerate() {
            word |= u64::from(byte) << (shift * 8);
        }
        h1 = (h1 ^ word).wrapping_mul(0x0000_0100_0000_01b3);
        h2 = (h2.rotate_left(13) ^ word).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }

    (h1, h2, bytes.len())
}

/// A PDF's base64 bytes. Its name stays local, as an image's does.
fn pdf_base64(pdf: &ImageInput) -> Result<String, BackendError> {
    if pdf.data.is_empty() {
        return Err(failure(
            FailureKind::InvalidRequest,
            "The PDF attachment is empty. Attach it again.",
        ));
    }

    Ok(cached_base64(&pdf.data))
}

/// One attachment as Rig content: an image, or a PDF document the model reads natively.
pub(crate) fn rig_content(attachment: &ImageInput) -> Result<UserContent, BackendError> {
    if !is_pdf(attachment) {
        return rig_image(attachment).map(UserContent::Image);
    }

    Ok(UserContent::Document(DocumentContent {
        data: DocumentData::File(DocumentSourceKind::Base64(pdf_base64(attachment)?)),
        media_type: Some(DocumentMediaType::PDF),
        additional_params: None,
    }))
}

/// Encodes `bytes` directly into a `data:{mime};base64,...` string in one allocation.
fn encode_data_url(mime: &str, bytes: &[u8]) -> String {
    let encoded = cached_base64(bytes);
    let mut url = String::with_capacity("data:;base64,".len() + mime.len() + encoded.len());
    url.push_str("data:");
    url.push_str(mime);
    url.push_str(";base64,");
    url.push_str(&encoded);

    url
}

/// One attachment as a Responses input part. OpenAI requires a file name with file
/// data, so a PDF goes under a generic one.
pub(crate) fn responses_part(attachment: &ImageInput) -> Result<Value, BackendError> {
    if !is_pdf(attachment) {
        return Ok(json!({"type": "input_image", "image_url": data_url(attachment)?}));
    }
    if attachment.data.is_empty() {
        return Err(failure(
            FailureKind::InvalidRequest,
            "The PDF attachment is empty. Attach it again.",
        ));
    }

    Ok(json!({
        "type": "input_file",
        "filename": "document.pdf",
        "file_data": encode_data_url(PDF_MIME_TYPE, &attachment.data),
    }))
}

pub(crate) fn data_url(image: &ImageInput) -> Result<String, BackendError> {
    let media_type = media_type(image)?;

    Ok(encode_data_url(media_type.to_mime_type(), &image.data))
}

pub(crate) fn rig_image(image: &ImageInput) -> Result<Image, BackendError> {
    let media_type = media_type(image)?;

    Ok(Image {
        data: DocumentSourceKind::Base64(cached_base64(&image.data)),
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
