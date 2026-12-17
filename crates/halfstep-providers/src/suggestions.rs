//! The model and request settings for next-message suggestions.
//!
//! A suggestion is one short line, so it goes to the fastest, cheapest model on the
//! connection the conversation already uses, with as little reasoning as that model
//! allows. It never moves to another connection or account.

use halfstep_core::{BackendError, ChatRequest, ModelSelection, Provider, ReasoningEffort};
use rig_core::catalog::ReasoningSupport;
use rig_core::completion::CompletionRequest;
use rig_core::completion::options::{Effort, Reasoning};
use serde_json::{Value, json};

use crate::{reasoning, responses, rig_backend};

/// Most output a suggestion may use when the model does not reason first. A
/// reasoning model's limit also counts its thinking, so it keeps its usual one and
/// reading stops early instead.
pub(crate) const MAX_OUTPUT_TOKENS: u64 = 256;

/// The fast model for suggestions on `chat`'s connection and account.
///
/// Returns `chat` itself when the connection has no known fast model, such as an
/// OpenRouter model from a vendor without one.
#[must_use]
pub(crate) fn suggestion_model(
    chat: &ModelSelection,
    models: &[crate::AvailableModel],
) -> ModelSelection {
    let prefix = match chat.provider {
        Provider::Anthropic => "claude-haiku-",
        Provider::ChatGpt | Provider::OpenAi => "gpt-",
        Provider::Gemini => "gemini-",
        Provider::OpenRouter if chat.model.starts_with("anthropic/") => "anthropic/claude-haiku-",
        Provider::OpenRouter if chat.model.starts_with("openai/") => "openai/gpt-",
        Provider::OpenRouter if chat.model.starts_with("google/gemini-") => "google/gemini-",
        Provider::OpenRouter => return chat.clone(),
    };
    let fast = models
        .iter()
        .filter(|model| {
            if prefix.contains("gemini-") {
                let id = model.id.as_str();

                return id.starts_with(prefix)
                    && id.split('-').any(|part| part == "flash")
                    && !["image", "tts", "live", "audio", "omni", "transcribe"]
                        .iter()
                        .any(|kind| id.split('-').any(|part| part == *kind));
            }

            (if chat.provider == Provider::Anthropic {
                model
                    .metadata
                    .family
                    .as_deref()
                    .map_or_else(|| model.id.starts_with(prefix), |family| family == "haiku")
            } else {
                model.id.starts_with(prefix)
            }) && (prefix.contains("haiku")
                || model
                    .id
                    .split('-')
                    .any(|part| matches!(part, "luna" | "nano" | "mini")))
        })
        .max_by_key(|model| {
            let rank = if prefix.contains("gemini-") {
                if model.id.split('-').any(|part| part == "lite") {
                    2
                } else {
                    1
                }
            } else if model.id.contains("luna") {
                3
            } else if model.id.contains("nano") {
                2
            } else {
                1
            };
            // A date suffix ends the version: `gpt-5-nano-2025-08-07` is version 5.
            let version: Vec<u32> = model
                .id
                .split(['-', '.', '/'])
                .filter_map(|part| part.parse().ok())
                .take_while(|number| *number <= reasoning::MAX_SIBLING_VERSION)
                .collect();

            (rank, version)
        });
    let Some(model) = fast else {
        return chat.clone();
    };

    ModelSelection {
        model: model.id.clone(),
        display_name: Some(model.name.clone()),
        ..chat.clone()
    }
}

/// The ChatGPT Responses body for a suggestion: the normal body with the least
/// reasoning. The output limit is left out, since reading stops early anyway.
pub(crate) fn responses_body(request: &ChatRequest) -> Result<Value, BackendError> {
    let mut body = responses::body(request)?;
    // A model whose lightest level is heavier than low keeps its default.
    let lightest = lightest_reasoning(&request.selection)
        .and_then(reasoning::from_rig_reasoning)
        .filter(|effort| {
            matches!(
                effort,
                ReasoningEffort::Off | ReasoningEffort::Minimal | ReasoningEffort::Low
            )
        });

    if let Some(effort) = lightest {
        body["reasoning"] = json!({ "effort": reasoning::wire_word(effort) });
    }

    Ok(body)
}

/// The Rig completion for a suggestion: the normal request with the least reasoning,
/// and a short output limit once reasoning is off.
pub(crate) fn completion(
    request: &ChatRequest,
    metadata: &crate::ModelMetadata,
) -> Result<CompletionRequest, BackendError> {
    let mut completion = rig_backend::request(request)?;

    let reasoning = if request.selection.provider == Provider::Gemini {
        lightest_reasoning(&request.selection)
    } else {
        match metadata.can_disable_thinking {
            Some(true) => Some(Reasoning::Off),
            Some(false) => None,
            None => lightest_reasoning(&request.selection),
        }
    };
    match reasoning {
        Some(Reasoning::Off) => {
            completion = completion
                .reasoning(Reasoning::Off)
                .max_tokens(MAX_OUTPUT_TOKENS);
        }
        Some(reasoning) => completion = completion.reasoning(reasoning),
        None => {}
    }

    Ok(completion)
}

/// The least reasoning `selection` accepts, or `None` to leave the model's default
/// when the catalog does not list its controls.
fn lightest_reasoning(selection: &ModelSelection) -> Option<Reasoning> {
    if selection.provider == Provider::Gemini {
        // Gemini's Interactions API accepts thinking levels, never Off or budgets.
        let levels = reasoning::reasoning_levels(selection, &crate::ModelMetadata::default())?;

        return levels
            .levels
            .into_iter()
            .find(|effort| matches!(effort, ReasoningEffort::Minimal | ReasoningEffort::Low))
            .map(reasoning::to_rig);
    }

    const LIGHTEST_FIRST: [Effort; 6] = [
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    let resolved = crate::context_windows::catalog_entry(selection)?;
    let ReasoningSupport::Listed {
        levels,
        can_disable,
        ..
    } = &resolved.spec.reasoning
    else {
        return None;
    };

    if *can_disable {
        return Some(Reasoning::Off);
    }

    LIGHTEST_FIRST
        .into_iter()
        .find(|effort| levels.contains(effort))
        .map(Reasoning::Effort)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(provider: Provider, model: &str) -> ModelSelection {
        ModelSelection {
            provider,
            model: model.to_owned(),
            display_name: Some("Shown".to_owned()),
            account_id: Some("account".to_owned()),
        }
    }

    #[test]
    fn suggestions_only_choose_an_available_fast_sibling_on_the_same_account() {
        let chat = selection(Provider::Anthropic, "claude-fable-5-2");
        assert_eq!(suggestion_model(&chat, &[]), chat);
        let models = ["claude-haiku-5-5", "claude-haiku-5-12"].map(|id| crate::AvailableModel {
            id: id.into(),
            name: id.into(),
            metadata: Default::default(),
        });
        let fast = suggestion_model(&chat, &models);
        assert_eq!(fast.model, "claude-haiku-5-12");
        assert_eq!(fast.account_id, chat.account_id);
        assert_eq!(fast.provider, chat.provider);
        let other = selection(Provider::OpenAi, "gpt-6-astra");
        assert_eq!(suggestion_model(&other, &models), other);
    }

    #[test]
    fn a_date_suffix_does_not_outrank_a_newer_version() {
        let chat = selection(Provider::OpenAi, "gpt-5.4");
        let models = ["gpt-5-nano-2025-08-07", "gpt-5.4-nano"].map(|id| crate::AvailableModel {
            id: id.into(),
            name: id.into(),
            metadata: Default::default(),
        });

        assert_eq!(suggestion_model(&chat, &models).model, "gpt-5.4-nano");
    }

    #[test]
    fn live_thinking_controls_override_stale_catalog_defaults() {
        let mut input = crate::responses::tests::request();
        input.selection.provider = Provider::Anthropic;
        input.selection.model = "claude-haiku-5-5".into();
        let metadata = crate::ModelMetadata {
            can_disable_thinking: Some(false),
            ..Default::default()
        };
        let prepared = completion(&input, &metadata).unwrap();
        assert_ne!(prepared.max_tokens, Some(256));

        input.selection.model = "claude-haiku-new".into();
        let metadata = crate::ModelMetadata {
            can_disable_thinking: Some(true),
            ..Default::default()
        };
        assert_eq!(completion(&input, &metadata).unwrap().max_tokens, Some(256));
    }

    #[test]
    fn chatgpt_suggestions_turn_reasoning_off_without_an_output_limit() {
        let mut input = crate::responses::tests::request();
        input.selection.model = "gpt-6-luna".to_owned();

        let body = responses_body(&input).unwrap();

        assert_eq!(body["reasoning"], json!({ "effort": "none" }));
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["input"], responses::body(&input).unwrap()["input"]);

        input.selection.model = "fixture-model".to_owned();
        assert!(responses_body(&input).unwrap().get("reasoning").is_none());
    }

    #[test]
    fn api_suggestions_limit_output_and_lower_reasoning() {
        use rig_core::providers::{anthropic, openai};
        use rig_core::wire::{Body, Mode, Wire};

        fn encoded(encoded: rig_core::wire::Encoded) -> Value {
            let Body::Bytes(bytes) = encoded.request.body() else {
                panic!("expected a JSON request");
            };

            serde_json::from_slice(bytes).unwrap()
        }

        let mut input = crate::responses::tests::request();
        input.selection.provider = Provider::Anthropic;
        input.selection.model = "claude-haiku-5-5".to_owned();
        let claude = encoded(
            anthropic::AnthropicConfig::new("test-key")
                .completion("claude-haiku-5-5")
                .encode(
                    completion(&input, &Default::default()).unwrap(),
                    Mode::Streaming,
                )
                .unwrap(),
        );

        assert_eq!(claude["max_tokens"], 256);
        assert!(
            claude
                .get("thinking")
                .is_none_or(|thinking| thinking["type"] == "disabled"),
            "{claude}"
        );

        input.selection.provider = Provider::OpenAi;
        input.selection.model = "gpt-5-nano".to_owned();
        let nano = encoded(
            openai::OpenAIConfig::new("test-key")
                .connect(rig_core::test_utils::SilentStreamingClient)
                .responses("gpt-5-nano")
                .wire
                .encode(
                    completion(&input, &Default::default()).unwrap(),
                    Mode::Streaming,
                )
                .unwrap(),
        );

        assert!(
            nano.get("max_output_tokens").is_none(),
            "thinking would count against a short limit"
        );
        assert_eq!(nano["reasoning"]["effort"], "minimal");

        input.selection.provider = Provider::Gemini;
        input.selection.model = "gemini-3.5-flash-lite".to_owned();
        let gemini_lite = encoded(
            rig_core::providers::gemini::GeminiConfig::new("test-key")
                .connect(rig_core::test_utils::SilentStreamingClient)
                .interactions("gemini-3.5-flash-lite")
                .wire
                .encode(
                    completion(&input, &Default::default()).unwrap(),
                    Mode::Streaming,
                )
                .unwrap(),
        );
        assert_eq!(
            gemini_lite["generation_config"]["thinking_level"],
            "minimal"
        );

        input.selection.model = "gemini-2.5-flash".to_owned();
        let gemini_25 = encoded(
            rig_core::providers::gemini::GeminiConfig::new("test-key")
                .connect(rig_core::test_utils::SilentStreamingClient)
                .interactions("gemini-2.5-flash")
                .wire
                .encode(
                    completion(&input, &Default::default()).unwrap(),
                    Mode::Streaming,
                )
                .unwrap(),
        );
        assert!(
            gemini_25
                .pointer("/generation_config/thinking_level")
                .is_none()
        );
    }

    #[test]
    fn gemini_suggestions_prefer_flash_lite_over_flash_and_skip_media_variants() {
        let chat = selection(Provider::Gemini, "gemini-4-neon");
        let models = [
            "gemini-4-neon",
            "gemini-3.8-flash",
            "gemini-3.8-flash-tts",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-lite-image",
        ]
        .map(|id| crate::AvailableModel {
            id: id.into(),
            name: id.into(),
            metadata: Default::default(),
        });

        assert_eq!(
            suggestion_model(&chat, &models).model,
            "gemini-3.5-flash-lite"
        );

        let router_chat = selection(Provider::OpenRouter, "google/gemini-4-neon");
        let router_models = ["google/gemini-3.8-flash", "google/gemini-3.5-flash-lite"].map(|id| {
            crate::AvailableModel {
                id: id.into(),
                name: id.into(),
                metadata: Default::default(),
            }
        });
        assert_eq!(
            suggestion_model(&router_chat, &router_models).model,
            "google/gemini-3.5-flash-lite"
        );
    }

    #[test]
    fn reasoning_is_turned_off_or_set_to_the_lowest_level() {
        assert_eq!(
            lightest_reasoning(&selection(Provider::ChatGpt, "gpt-6-luna")),
            Some(Reasoning::Off)
        );
        assert_eq!(
            lightest_reasoning(&selection(Provider::OpenAi, "gpt-5-nano")),
            Some(Reasoning::Effort(Effort::Minimal))
        );
        assert_eq!(
            lightest_reasoning(&selection(Provider::ChatGpt, "gpt-6.1-sol")),
            Some(Reasoning::Effort(Effort::Low))
        );
        assert_eq!(
            lightest_reasoning(&selection(Provider::OpenAi, "fixture-model")),
            None
        );
    }
}
