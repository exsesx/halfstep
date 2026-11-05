//! Model input limits from Rig's built-in catalog, used to size each conversation's context.

use halfstep_core::{ModelSelection, Provider};
use rig_core::catalog::Catalog;

/// The most input tokens `selection` accepts in one request, when the catalog lists it.
///
/// The catalog is compiled into Rig from models.dev, so a model released after this
/// build is unknown and the chat core falls back to its default window. Dated
/// snapshots of a listed model resolve to that model.
#[must_use]
pub fn context_window(selection: &ModelSelection) -> Option<usize> {
    let resolved = Catalog::builtin()
        .resolve(&format!(
            "{}/{}",
            vendor(selection.provider),
            selection.model
        ))
        .ok()?;

    resolved
        .spec
        .input_limit()
        .and_then(|tokens| usize::try_from(tokens).ok())
}

/// The most output tokens `selection` can write in one reply, when the catalog lists it.
pub(crate) fn output_limit(selection: &ModelSelection) -> Option<u64> {
    Catalog::builtin()
        .resolve(&format!(
            "{}/{}",
            vendor(selection.provider),
            selection.model
        ))
        .ok()?
        .spec
        .max_output_tokens
        .map(u64::from)
}

/// The catalog's name for `provider`'s connection.
pub(crate) fn vendor(provider: Provider) -> &'static str {
    match provider {
        Provider::ChatGpt => "chatgpt",
        Provider::OpenAi => "openai",
        Provider::Anthropic => "anthropic",
        Provider::OpenRouter => "openrouter",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(provider: Provider, model: &str) -> ModelSelection {
        ModelSelection {
            provider,
            model: model.to_owned(),
            display_name: None,
            account_id: None,
        }
    }

    #[test]
    fn catalog_models_report_their_input_limit_and_unknown_ones_none() {
        assert_eq!(
            context_window(&selection(Provider::Anthropic, "claude-sonnet-5-5")),
            Some(1_000_000)
        );
        assert_eq!(
            context_window(&selection(Provider::ChatGpt, "gpt-6.1-sol")),
            Some(922_000),
            "the input cap below the 1.05M window applies"
        );
        assert_eq!(
            context_window(&selection(
                Provider::OpenRouter,
                "anthropic/claude-sonnet-5.5"
            )),
            Some(1_000_000)
        );
        assert_eq!(
            context_window(&selection(Provider::OpenAi, "fixture-model")),
            None
        );
    }
}
