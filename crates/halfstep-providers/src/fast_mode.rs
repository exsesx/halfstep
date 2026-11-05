//! Which models run fast, and what a fast reply adds to its request.
//!
//! Rig's catalog, compiled from models.dev, lists each model's service modes with
//! the body fields a request in that mode sends: `service_tier: "priority"` for
//! OpenAI and ChatGPT plan usage, `speed: "fast"` for Claude. OpenRouter lists none.

use halfstep_core::{
    BackendError, ChatRequest, FailureKind, ModelSelection, Provider, ProviderCode, RequestPurpose,
    Speed,
};
use rig_core::catalog::Catalog;
use serde_json::{Map, Value};

/// Claude models whose fast mode is a research preview behind a waitlist or due to
/// be removed, so most keys get an error. Claude Opus 5.5's is generally available.
const PREVIEW_ONLY: [&str; 2] = ["claude-opus-5", "claude-opus-4-8"];

/// Whether `selection` offers fast mode on its connection.
#[must_use]
pub fn supports_fast_mode(selection: &ModelSelection) -> bool {
    fast_fields(selection).is_some()
}

/// The fields a fast reply adds to `request`'s body, or `None` when it runs at the
/// standard speed: not a reply, not turned on, or not offered by the model.
pub(crate) fn request_fields(request: &ChatRequest) -> Option<Map<String, Value>> {
    if request.purpose != RequestPurpose::Reply || request.speed != Speed::Fast {
        return None;
    }

    fast_fields(&request.selection)
}

/// Names fast mode when ChatGPT plan usage rejects a fast reply's tier, so the user
/// knows what to turn off. Other failures pass through unchanged.
pub(crate) fn explain_rejection(request: &ChatRequest, error: BackendError) -> BackendError {
    let unsupported = error.diagnostic().provider_code
        == Some(ProviderCode::SubscriptionSharingUnsupportedCapability);
    if !unsupported || request_fields(request).is_none() {
        return error;
    }

    let mut explained = BackendError::new(
        FailureKind::ModelUnavailable,
        "Fast mode isn't available for this model on your ChatGPT plan. Turn off fast mode beside the model name and try again.",
    )
    .with_provider_code("subscription_sharing_unsupported_capability");

    if let Some(status) = error.diagnostic().http_status {
        explained = explained.with_http_status(status);
    }

    explained
}

fn fast_fields(selection: &ModelSelection) -> Option<Map<String, Value>> {
    let resolved = Catalog::builtin()
        .resolve(&format!(
            "{}/{}",
            crate::context_windows::vendor(selection.provider),
            selection.model
        ))
        .ok()?;

    // The catalog id, so a dated snapshot of a preview model is left out too.
    if selection.provider == Provider::Anthropic
        && PREVIEW_ONLY.contains(&resolved.spec.id.as_str())
    {
        return None;
    }

    let mode = resolved.spec.details.modes.get("fast")?;

    // The catalog also names Claude's beta header, which Opus 5.5 no longer needs.
    match mode.provider.as_ref()?.body.as_ref()? {
        Value::Object(fields) if !fields.is_empty() => Some(fields.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn selection(provider: Provider, model: &str) -> ModelSelection {
        ModelSelection {
            provider,
            model: model.to_owned(),
            display_name: None,
            account_id: None,
        }
    }

    #[test]
    fn fast_mode_is_offered_where_the_provider_documents_it() {
        let offered = [
            (
                Provider::ChatGpt,
                "gpt-6.1-sol",
                json!({"service_tier": "priority"}),
            ),
            (
                Provider::ChatGpt,
                "gpt-6-luna",
                json!({"service_tier": "priority"}),
            ),
            (
                Provider::OpenAi,
                "gpt-6-astra",
                json!({"service_tier": "priority"}),
            ),
            (
                Provider::OpenAi,
                "gpt-5.4-mini",
                json!({"service_tier": "priority"}),
            ),
            (
                Provider::Anthropic,
                "claude-opus-5-5",
                json!({"speed": "fast"}),
            ),
        ];

        for (provider, model, fields) in offered {
            let selection = selection(provider, model);

            assert!(supports_fast_mode(&selection), "{model}");
            assert_eq!(Value::Object(fast_fields(&selection).unwrap()), fields);
        }
    }

    #[test]
    fn models_without_a_generally_available_fast_mode_never_offer_it() {
        let standard_only = [
            (Provider::Anthropic, "claude-sonnet-5-5"),
            (Provider::Anthropic, "claude-haiku-5-5"),
            (Provider::Anthropic, "claude-opus-5"),
            (Provider::Anthropic, "claude-opus-4-8"),
            (Provider::OpenAi, "gpt-5-nano"),
            (Provider::OpenRouter, "anthropic/claude-opus-5.5"),
            (Provider::OpenRouter, "openai/gpt-6.1-sol"),
            (Provider::OpenAi, "fixture-model"),
        ];

        for (provider, model) in standard_only {
            assert!(!supports_fast_mode(&selection(provider, model)), "{model}");
        }
    }

    #[test]
    fn a_plan_rejection_of_a_fast_reply_names_fast_mode() {
        let mut request = crate::responses::tests::request();
        request.selection = selection(Provider::ChatGpt, "gpt-6.1-sol");
        let rejection = || {
            crate::responses::api_error(
                Some(400),
                Some("subscription_sharing_unsupported_capability"),
            )
        };

        let standard = explain_rejection(&request, rejection());
        assert!(!standard.message().contains("Fast mode"));

        request.speed = Speed::Fast;
        let fast = explain_rejection(&request, rejection());
        assert!(fast.message().contains("Fast mode"));
        assert_eq!(fast.kind(), FailureKind::ModelUnavailable);
        assert_eq!(fast.diagnostic().http_status, Some(400));

        let limit = explain_rejection(
            &request,
            crate::responses::api_error(
                Some(429),
                Some("subscription_sharing_usage_limit_exceeded"),
            ),
        );
        assert!(
            !limit.message().contains("Fast mode"),
            "other failures pass through"
        );
    }

    #[test]
    fn only_replies_turned_fast_add_fields() {
        let mut request = crate::responses::tests::request();
        request.selection = selection(Provider::ChatGpt, "gpt-6.1-sol");
        assert!(request_fields(&request).is_none(), "standard by default");

        request.speed = Speed::Fast;
        assert!(request_fields(&request).is_some());

        for purpose in [
            RequestPurpose::Summary,
            RequestPurpose::Suggestion,
            RequestPurpose::Title,
        ] {
            request.purpose = purpose;

            assert!(request_fields(&request).is_none(), "{purpose:?}");
        }
    }
}
