//! The model and request settings for next-message suggestions.
//!
//! A suggestion is one short line, so it goes to the fastest, cheapest model on the
//! connection the conversation already uses, with as little reasoning as that model
//! allows. It never moves to another connection or account.

use halfstep_core::{BackendError, ChatRequest, ModelSelection, Provider};
use rig_core::catalog::{Catalog, ReasoningSupport};
use rig_core::completion::CompletionRequest;
use rig_core::completion::options::{Effort, Reasoning};
use serde_json::{Value, json};

use crate::{responses, rig_backend};

/// Most output a suggestion may use when the model does not reason first. A
/// reasoning model's limit also counts its thinking, so it keeps its usual one and
/// reading stops early instead.
const MAX_OUTPUT_TOKENS: u64 = 256;

/// The fast model for suggestions on `chat`'s connection and account.
///
/// Returns `chat` itself when the connection has no known fast model, such as an
/// OpenRouter model from a vendor without one.
#[must_use]
pub fn suggestion_model(chat: &ModelSelection) -> ModelSelection {
    let fast = match chat.provider {
        Provider::Anthropic => Some("claude-haiku-5-5"),
        Provider::ChatGpt | Provider::OpenAi => Some("gpt-6-luna"),
        Provider::OpenRouter => match chat.model.split_once('/') {
            Some(("anthropic", _)) => Some("anthropic/claude-haiku-5.5"),
            Some(("openai", _)) => Some("openai/gpt-6-luna"),
            _ => None,
        },
    };

    match fast {
        Some(model) if model != chat.model => ModelSelection {
            provider: chat.provider,
            model: model.to_owned(),
            display_name: None,
            account_id: chat.account_id.clone(),
        },
        _ => chat.clone(),
    }
}

/// The ChatGPT Responses body for a suggestion: the normal body with the least
/// reasoning. The output limit is left out, since reading stops early anyway.
pub(crate) fn responses_body(request: &ChatRequest) -> Result<Value, BackendError> {
    let mut body = responses::body(request)?;
    if let Some(effort) = lightest_reasoning(&request.selection).and_then(responses_effort) {
        body["reasoning"] = json!({ "effort": effort });
    }

    Ok(body)
}

/// The Rig completion for a suggestion: the normal request with the least reasoning,
/// and a short output limit once reasoning is off.
pub(crate) fn completion(request: &ChatRequest) -> Result<CompletionRequest, BackendError> {
    let mut completion = rig_backend::request(request)?;

    match lightest_reasoning(&request.selection) {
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
    const LIGHTEST_FIRST: [Effort; 6] = [
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    let resolved = Catalog::builtin()
        .resolve(&format!(
            "{}/{}",
            crate::context_windows::vendor(selection.provider),
            selection.model
        ))
        .ok()?;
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

/// The Responses API spelling of `reasoning`, which Rig does not encode for the
/// ChatGPT connection.
fn responses_effort(reasoning: Reasoning) -> Option<&'static str> {
    match reasoning {
        Reasoning::Off => Some("none"),
        Reasoning::Effort(Effort::Minimal) => Some("minimal"),
        Reasoning::Effort(Effort::Low) => Some("low"),
        _ => None,
    }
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
    fn suggestions_use_the_fast_model_on_the_same_connection_and_account() {
        let cases = [
            (Provider::Anthropic, "claude-sonnet-5-5", "claude-haiku-5-5"),
            (Provider::ChatGpt, "gpt-6.1-sol", "gpt-6-luna"),
            (Provider::OpenAi, "gpt-6-astra", "gpt-6-luna"),
            (
                Provider::OpenRouter,
                "anthropic/claude-sonnet-5.5",
                "anthropic/claude-haiku-5.5",
            ),
            (
                Provider::OpenRouter,
                "openai/gpt-6-sol",
                "openai/gpt-6-luna",
            ),
        ];

        for (provider, chat, fast) in cases {
            let suggested = suggestion_model(&selection(provider, chat));

            assert_eq!(suggested.provider, provider, "{chat}");
            assert_eq!(suggested.model, fast, "{chat}");
            assert_eq!(suggested.account_id.as_deref(), Some("account"), "{chat}");
            assert_eq!(suggested.display_name, None, "{chat}");
        }

        // Models without a fast sibling, and fast models themselves, suggest as is.
        let chat = selection(Provider::OpenRouter, "mistralai/mistral-large");
        assert_eq!(suggestion_model(&chat), chat);

        let fast = selection(Provider::Anthropic, "claude-haiku-5-5");
        assert_eq!(suggestion_model(&fast), fast);
    }

    #[test]
    fn every_fast_model_is_a_cheap_catalog_model() {
        for (vendor, model) in [
            ("anthropic", "claude-haiku-5-5"),
            ("openai", "gpt-6-luna"),
            ("chatgpt", "gpt-6-luna"),
            ("openrouter", "anthropic/claude-haiku-5.5"),
            ("openrouter", "openai/gpt-6-luna"),
        ] {
            let resolved = Catalog::builtin()
                .resolve(&format!("{vendor}/{model}"))
                .unwrap_or_else(|_| panic!("{vendor}/{model} is in Rig's catalog"));

            assert!(!resolved.spec.deprecated, "{vendor}/{model}");
            if let Some(pricing) = resolved.spec.pricing {
                assert!(pricing.input <= 0.2, "{vendor}/{model} input price");
            }
        }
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
                .encode(completion(&input).unwrap(), Mode::Streaming)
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
                .encode(completion(&input).unwrap(), Mode::Streaming)
                .unwrap(),
        );

        assert!(
            nano.get("max_output_tokens").is_none(),
            "thinking would count against a short limit"
        );
        assert_eq!(nano["reasoning"]["effort"], "minimal");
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
