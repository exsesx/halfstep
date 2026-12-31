//! Bundled limits and family fallbacks used when live catalog limits are unavailable.

use halfstep_core::{ModelSelection, Provider};
use rig_core::catalog::{Catalog, Resolved};
use rig_core::providers::registry::ProviderId;

/// Input limit from the bundled catalog, then a family default for newer models.
/// Live account metadata takes precedence in `Connections`.
#[must_use]
pub fn context_window(selection: &ModelSelection) -> Option<usize> {
    catalog_entry(selection)
        .and_then(|entry| entry.spec.input_limit())
        .and_then(|tokens| usize::try_from(tokens).ok())
        .or_else(|| Some(family_limits(selection).0))
}

pub(crate) fn output_limit(selection: &ModelSelection) -> Option<u64> {
    catalog_entry(selection)
        .and_then(|entry| entry.spec.max_output_tokens)
        .map(u64::from)
        .or_else(|| Some(family_limits(selection).1))
}

fn family_limits(selection: &ModelSelection) -> (usize, u64) {
    let id = selection
        .model
        .rsplit('/')
        .next()
        .unwrap_or(&selection.model);
    if [
        "claude-fable-",
        "claude-opus-",
        "claude-sonnet-",
        "claude-haiku-",
    ]
    .iter()
    .any(|family| id.starts_with(family))
    {
        return (1_000_000, 128_000);
    }
    if id.starts_with("gpt-6-") || id.starts_with("gpt-6.") {
        return (922_000, 128_000);
    }
    if id.starts_with("gemini-") {
        return (1_048_576, 65_536);
    }

    (128_000, 128_000)
}

/// `selection`'s catalog entry, found under its connection's name in the catalog.
pub(crate) fn catalog_entry(selection: &ModelSelection) -> Option<Resolved<'static>> {
    listed_entry(selection.provider, &selection.model)
}

/// The catalog entry `provider` lists as `model`, or a dated snapshot's base entry.
///
/// A miss does not look for close matches the way `Catalog::resolve` does, so the
/// lookup stays cheap enough to run on every frame.
pub(crate) fn listed_entry(provider: Provider, model: &str) -> Option<Resolved<'static>> {
    let vendor = ProviderId::catalog(vendor(provider))?;

    Catalog::builtin().get(vendor, model)
}

fn vendor(provider: Provider) -> &'static str {
    match provider {
        Provider::ChatGpt => "chatgpt",
        Provider::OpenAi => "openai",
        Provider::Anthropic => "anthropic",
        Provider::Gemini => "gcp.gemini",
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

    /// Recheck the pinned limits against Rig's models.dev catalog on upgrades.
    #[test]
    fn catalog_models_keep_their_limits_and_new_families_get_defaults() {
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

        for (id, output) in [("gemini-4-argon", 32_768), ("gemini-4-neon", 65_536)] {
            let model = selection(Provider::Gemini, id);

            assert!(catalog_entry(&model).is_some(), "{id} should be listed");
            assert_eq!(context_window(&model), Some(1_048_576), "{id}");
            assert_eq!(output_limit(&model), Some(output), "{id}");
        }

        for (provider, id, input, output) in [
            (Provider::Anthropic, "claude-fable-5-3", 1_000_000, 128_000),
            (Provider::OpenAi, "gpt-6.3-astra", 922_000, 128_000),
            (Provider::Gemini, "gemini-4-neon-preview", 1_048_576, 65_536),
            (Provider::OpenAi, "fixture-model", 128_000, 128_000),
        ] {
            let model = selection(provider, id);

            assert!(catalog_entry(&model).is_none(), "{id} is now listed");
            assert_eq!(context_window(&model), Some(input), "{id}");
            assert_eq!(output_limit(&model), Some(output), "{id}");
        }
    }
}
