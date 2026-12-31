//! Which models run fast, and what a fast reply adds to its request.
//!
//! Rig's catalog, compiled from models.dev, lists each model's service modes with
//! the body fields a request in that mode sends: `service_tier: "priority"` for
//! OpenAI and ChatGPT plan usage, `speed: "fast"` for Claude. OpenRouter lists none.

use halfstep_core::{ChatRequest, ModelSelection, Provider, RequestPurpose, Speed};
use serde_json::{Map, Value};

/// Claude models whose fast mode is a research preview behind a waitlist or due to
/// be removed, so most keys get an error. Claude Opus 5.5's is generally available.
const PREVIEW_ONLY: [&str; 2] = ["claude-opus-5", "claude-opus-4-8"];

/// Whether the catalog lists fast mode for `selection` on its connection, leaving
/// out research previews. It does not check the account's entitlement.
#[must_use]
pub fn supports_fast_mode(selection: &ModelSelection) -> bool {
    let Some(resolved) = crate::context_windows::catalog_entry(selection) else {
        let id = selection.model.as_str();

        return match selection.provider {
            Provider::Anthropic => {
                at_least(id, "claude-fable-", (5, 2)) || at_least(id, "claude-opus-", (5, 5))
            }
            Provider::OpenAi | Provider::ChatGpt => at_least(id, "gpt-", (6, 0)),
            Provider::Gemini | Provider::OpenRouter => false,
        };
    };

    if selection.provider == Provider::Anthropic
        && PREVIEW_ONLY.contains(&resolved.spec.id.as_str())
    {
        return false;
    }

    let Some(mode) = resolved.spec.details.modes.get("fast") else {
        return false;
    };

    matches!(
        mode.provider.as_ref().and_then(|p| p.body.as_ref()),
        Some(Value::Object(fields)) if !fields.is_empty()
    )
}

/// The fields a fast reply adds to `request`'s body, or `None` when it runs at the
/// standard speed: not a reply, not turned on, or not offered by the model.
pub(crate) fn request_fields(request: &ChatRequest) -> Option<Map<String, Value>> {
    if request.purpose != RequestPurpose::Reply || request.speed != Speed::Fast {
        return None;
    }

    fast_fields(&request.selection)
}

fn fast_fields(selection: &ModelSelection) -> Option<Map<String, Value>> {
    let resolved = crate::context_windows::catalog_entry(selection);
    if resolved.is_none() {
        let id = selection.model.as_str();
        let fields = match selection.provider {
            Provider::Anthropic
                if at_least(id, "claude-fable-", (5, 2))
                    || at_least(id, "claude-opus-", (5, 5)) =>
            {
                serde_json::json!({"speed": "fast"})
            }
            Provider::OpenAi | Provider::ChatGpt if at_least(id, "gpt-", (6, 0)) => {
                serde_json::json!({"service_tier": "priority"})
            }
            _ => return None,
        };

        return fields.as_object().cloned();
    }
    let resolved = resolved?;

    if selection.provider == Provider::Anthropic
        && PREVIEW_ONLY.contains(&resolved.spec.id.as_str())
    {
        return None;
    }

    let mode = resolved.spec.details.modes.get("fast")?;

    match mode.provider.as_ref()?.body.as_ref()? {
        Value::Object(fields) if !fields.is_empty() => Some(fields.clone()),
        _ => None,
    }
}

fn at_least(id: &str, prefix: &str, minimum: (u32, u32)) -> bool {
    let Some(version) = id.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = version.split(['-', '.']);
    let Some(major) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    let minor = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);

    (major, minor) >= minimum
}

/// Recheck the pinned fast modes against Rig's models.dev catalog on upgrades.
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
            (Provider::Gemini, "gemini-4-neon"),
            (Provider::Gemini, "gemini-3.8-flash"),
            (Provider::OpenAi, "fixture-model"),
        ];

        for (provider, model) in standard_only {
            assert!(!supports_fast_mode(&selection(provider, model)), "{model}");
        }
    }

    #[test]
    fn new_supported_family_members_offer_fast_mode() {
        let fast = json!({"speed": "fast"});
        let priority = json!({"service_tier": "priority"});

        for (provider, id, fields) in [
            (Provider::Anthropic, "claude-fable-5-3", &fast),
            (Provider::Anthropic, "claude-opus-5-9", &fast),
            (Provider::OpenAi, "gpt-6.3-astra", &priority),
            (Provider::ChatGpt, "gpt-6.3-astra", &priority),
        ] {
            let selection = selection(provider, id);

            assert!(
                crate::context_windows::catalog_entry(&selection).is_none(),
                "{id} is now listed; choose an unlisted family member"
            );
            assert!(supports_fast_mode(&selection), "{id}");
            assert_eq!(
                &Value::Object(fast_fields(&selection).unwrap()),
                fields,
                "{id}"
            );
        }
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
