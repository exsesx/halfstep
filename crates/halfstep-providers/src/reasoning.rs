//! Which thinking efforts a model accepts, and how a reply asks for one.
//!
//! Rig's bundled catalog lists the effort levels of most models, and Rig refuses a
//! level a listed model lacks. A newer model it does not list takes the levels its
//! live catalog reports (Anthropic's Models API), or else those of the nearest older
//! sibling the catalog lists. Live metadata decides whether thinking can be turned
//! off. Thinking budgets are never sent.

use halfstep_core::{ChatRequest, ModelSelection, Provider, ReasoningEffort, RequestPurpose};
use rig_core::catalog::ReasoningSupport;
use rig_core::completion::options::{Effort, Reasoning};

use crate::ModelMetadata;
use crate::context_windows::{catalog_entry, listed_entry};

/// Highest number read as a model version; larger numbers are dates or build
/// numbers, not versions.
pub(crate) const MAX_SIBLING_VERSION: u32 = 99;

/// The effort levels a model accepts on its connection, lightest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningLevels {
    /// The accepted levels; [`ReasoningEffort::Off`] comes first, and only where
    /// thinking can be turned off.
    pub levels: Vec<ReasoningEffort>,
    /// The level the provider uses when a request names none, when documented.
    pub default: Option<ReasoningEffort>,
}

/// The effort levels `selection` accepts, given its live catalog `metadata`.
///
/// `None` when the model does not reason, takes no effort level (such as a model
/// with only a thinking budget), or nothing is known about it.
#[must_use]
pub fn reasoning_levels(
    selection: &ModelSelection,
    metadata: &ModelMetadata,
) -> Option<ReasoningLevels> {
    let entry = catalog_entry(selection);
    let support = entry.as_ref().map(|entry| &entry.spec.reasoning);

    let (efforts, default, catalog_off) = match support {
        Some(ReasoningSupport::None) => return None,
        Some(ReasoningSupport::Listed {
            levels,
            can_disable,
            default,
            ..
        }) => (portable(levels), *default, Some(*can_disable)),
        _ => {
            if selection.provider == Provider::Gemini
                && metadata.effort_levels.is_none()
                && let Some((levels, default)) = gemini_family_levels(&selection.model)
            {
                return Some(ReasoningLevels { levels, default });
            }

            let sibling_needed = metadata.effort_levels.is_none()
                || support.and_then(ReasoningSupport::default_effort).is_none();
            let sibling = sibling_needed.then(|| older_sibling(selection)).flatten();
            let sibling = sibling.as_ref();
            let efforts = metadata
                .effort_levels
                .clone()
                .or_else(|| sibling.and_then(|support| support.levels().map(portable)))?;
            let default = support
                .and_then(ReasoningSupport::default_effort)
                .or_else(|| sibling.and_then(ReasoningSupport::default_effort));

            (efforts, default, None)
        }
    };

    let mut efforts: Vec<ReasoningEffort> = efforts
        .into_iter()
        .filter(|effort| *effort != ReasoningEffort::Off)
        .filter(|effort| {
            selection.provider != Provider::Anthropic || *effort != ReasoningEffort::Minimal
        })
        .collect();

    if efforts.is_empty() {
        return None;
    }

    let off = selection.provider != Provider::Gemini
        && match metadata.can_disable_thinking {
            Some(live) => live && catalog_off != Some(false),
            None => catalog_off == Some(true),
        };

    if off {
        efforts.insert(0, ReasoningEffort::Off);
    }

    Some(ReasoningLevels {
        levels: efforts,
        default: default.and_then(from_rig),
    })
}

/// Thinking levels for Gemini 4 models released after Rig's bundled catalog snapshot.
fn gemini_family_levels(model: &str) -> Option<(Vec<ReasoningEffort>, Option<ReasoningEffort>)> {
    if model == "gemini-4-neon"
        || model.starts_with("gemini-4-neon-")
        || model == "gemini-4-hydrogen"
        || model.starts_with("gemini-4-hydrogen-")
    {
        return Some((
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
            ],
            Some(ReasoningEffort::High),
        ));
    }

    if model.starts_with("gemini-4-") {
        return Some((
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
            Some(ReasoningEffort::Medium),
        ));
    }

    None
}

/// The effort a reply asks for: the request's chosen level when it is a reply and
/// the model still accepts that level, so a stale choice sends nothing.
pub(crate) fn reply_reasoning(
    request: &ChatRequest,
    metadata: &ModelMetadata,
) -> Option<ReasoningEffort> {
    if request.purpose != RequestPurpose::Reply {
        return None;
    }

    let effort = request.effort?;
    let accepted = reasoning_levels(&request.selection, metadata)?;

    accepted.levels.contains(&effort).then_some(effort)
}

/// Rig's reasoning setting for `effort`.
pub(crate) fn to_rig(effort: ReasoningEffort) -> Reasoning {
    match effort {
        ReasoningEffort::Off => Reasoning::Off,
        ReasoningEffort::Minimal => Reasoning::Effort(Effort::Minimal),
        ReasoningEffort::Low => Reasoning::Effort(Effort::Low),
        ReasoningEffort::Medium => Reasoning::Effort(Effort::Medium),
        ReasoningEffort::High => Reasoning::Effort(Effort::High),
        ReasoningEffort::XHigh => Reasoning::Effort(Effort::XHigh),
        ReasoningEffort::Max => Reasoning::Effort(Effort::Max),
    }
}

/// The portable effort for Rig's `reasoning`, or `None` for a budget.
pub(crate) fn from_rig_reasoning(reasoning: Reasoning) -> Option<ReasoningEffort> {
    match reasoning {
        Reasoning::Off => Some(ReasoningEffort::Off),
        Reasoning::Effort(effort) => from_rig(effort),
        _ => None,
    }
}

/// The wire word for `effort`: the Responses API's `reasoning.effort` value, and
/// the level's key in Anthropic's model capabilities.
pub(crate) const fn wire_word(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

fn from_rig(effort: Effort) -> Option<ReasoningEffort> {
    match effort {
        Effort::Minimal => Some(ReasoningEffort::Minimal),
        Effort::Low => Some(ReasoningEffort::Low),
        Effort::Medium => Some(ReasoningEffort::Medium),
        Effort::High => Some(ReasoningEffort::High),
        Effort::XHigh => Some(ReasoningEffort::XHigh),
        Effort::Max => Some(ReasoningEffort::Max),
        _ => None,
    }
}

fn portable(levels: &[Effort]) -> Vec<ReasoningEffort> {
    levels.iter().copied().filter_map(from_rig).collect()
}

/// The reasoning controls of the nearest older model the catalog lists in
/// `selection`'s family.
fn older_sibling(selection: &ModelSelection) -> Option<ReasoningSupport> {
    let (start, end) = last_number(&selection.model)?;
    let version = selection.model[start..end].parse::<u32>().ok()?;
    if version > MAX_SIBLING_VERSION {
        return None;
    }

    let (before, after) = (&selection.model[..start], &selection.model[end..]);
    let mut candidate = String::with_capacity(selection.model.len());
    let find_listed = |id: &str| {
        let entry = listed_entry(selection.provider, id)?;

        matches!(entry.spec.reasoning, ReasoningSupport::Listed { .. })
            .then(|| entry.spec.reasoning.clone())
    };

    for older in (0..version).rev() {
        candidate.clear();
        let _ = std::fmt::Write::write_fmt(&mut candidate, format_args!("{before}{older}{after}"));
        if let Some(found) = find_listed(&candidate) {
            return Some(found);
        }
    }

    if let Some(major) = before.strip_suffix(['-', '.'])
        && major.ends_with(|character: char| character.is_ascii_digit())
    {
        candidate.clear();
        candidate.push_str(major);
        candidate.push_str(after);

        return find_listed(&candidate);
    }

    None
}

/// Older ids in `id`'s family, nearest first, by walking its last version number
/// down: `claude-fable-5-2` gives `claude-fable-5-1`, `claude-fable-5-0`, then
/// `claude-fable-5`; `gpt-6.2-astra` gives `gpt-6.1-astra`, `gpt-6.0-astra`, then
/// `gpt-6-astra`.
#[cfg(test)]
fn older_ids(id: &str) -> Vec<String> {
    let Some((start, end)) = last_number(id) else {
        return Vec::new();
    };
    let Ok(version) = id[start..end].parse::<u32>() else {
        return Vec::new();
    };

    if version > MAX_SIBLING_VERSION {
        return Vec::new();
    }

    let (before, after) = (&id[..start], &id[end..]);
    let mut ids: Vec<String> = (0..version)
        .rev()
        .map(|older| format!("{before}{older}{after}"))
        .collect();

    // A minor version can also be left out; a major one cannot.
    if let Some(major) = before.strip_suffix(['-', '.'])
        && major.ends_with(|character: char| character.is_ascii_digit())
    {
        ids.push(format!("{major}{after}"));
    }

    ids
}

/// The byte range of the last all-digit segment of `id`, between `-`, `.` or `/`.
fn last_number(id: &str) -> Option<(usize, usize)> {
    let mut found = None;
    let mut start = 0;

    let boundaries = id
        .char_indices()
        .filter(|(_, character)| matches!(character, '-' | '.' | '/'))
        .map(|(index, _)| index)
        .chain([id.len()]);

    for end in boundaries {
        let segment = &id[start..end];

        if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) {
            found = Some((start, end));
        }

        start = end + 1;
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReasoningEffort::{High, Low, Max, Medium, Minimal, Off, XHigh};

    fn selection(provider: Provider, model: &str) -> ModelSelection {
        ModelSelection {
            provider,
            model: model.to_owned(),
            display_name: None,
            account_id: None,
        }
    }

    fn live(can_disable_thinking: Option<bool>) -> ModelMetadata {
        ModelMetadata {
            can_disable_thinking,
            ..ModelMetadata::default()
        }
    }

    #[test]
    fn listed_models_offer_their_catalog_levels_and_default() {
        let opus = selection(Provider::Anthropic, "claude-opus-5-5");

        let levels = reasoning_levels(&opus, &live(Some(false)));

        assert_eq!(
            levels,
            Some(ReasoningLevels {
                levels: vec![Low, Medium, High, XHigh, Max],
                default: Some(Medium),
            })
        );

        let luna = reasoning_levels(
            &selection(Provider::ChatGpt, "gpt-6-luna"),
            &ModelMetadata::default(),
        )
        .expect("listed model");
        assert_eq!(luna.levels, [Off, Low, Medium, High, XHigh, Max]);

        let nano = reasoning_levels(
            &selection(Provider::OpenAi, "gpt-5-nano"),
            &ModelMetadata::default(),
        )
        .expect("listed model");
        assert_eq!(nano.levels, [Minimal, Low, Medium, High]);
    }

    #[test]
    fn an_unlisted_model_borrows_its_nearest_older_siblings_levels_without_off() {
        let fable = selection(Provider::Anthropic, "claude-fable-5-3");
        let astra = selection(Provider::OpenAi, "gpt-6.3-astra");
        let router = selection(Provider::OpenRouter, "anthropic/claude-opus-5.6");
        for model in [&fable, &astra, &router] {
            assert!(
                catalog_entry(model).is_none(),
                "{} is now listed",
                model.model
            );
        }

        let levels = reasoning_levels(&fable, &ModelMetadata::default());

        assert_eq!(
            levels,
            Some(ReasoningLevels {
                levels: vec![Low, Medium, High, XHigh, Max],
                default: Some(High),
            })
        );

        let astra =
            reasoning_levels(&astra, &ModelMetadata::default()).expect("gpt-6.2-astra is listed");
        assert_eq!(astra.levels, [Low, Medium, High, XHigh, Max]);
        assert_eq!(astra.default, Some(Medium));

        let router = reasoning_levels(&router, &ModelMetadata::default())
            .expect("anthropic/claude-opus-5.5 is listed");
        assert_eq!(router.levels.first(), Some(&Minimal));
    }

    #[test]
    fn an_unlisted_model_prefers_its_live_levels() {
        let metadata = ModelMetadata {
            effort_levels: Some(vec![Minimal, Low, High]),
            ..ModelMetadata::default()
        };

        let levels = reasoning_levels(
            &selection(Provider::Anthropic, "claude-fable-5-3"),
            &metadata,
        );

        assert_eq!(
            levels,
            Some(ReasoningLevels {
                levels: vec![Low, High],
                default: Some(High),
            }),
            "Claude has no minimal level; the default still comes from the sibling"
        );
    }

    #[test]
    fn models_without_effort_levels_offer_none() {
        for (provider, model) in [
            (Provider::OpenAi, "gpt-4.1"),
            (Provider::OpenAi, "fixture-model"),
            (Provider::Anthropic, "fixture-model"),
            (Provider::Anthropic, "claude-haiku-4-5"),
            (Provider::Gemini, "gemini-2.5-flash"),
            (Provider::Gemini, "fixture-model"),
        ] {
            assert_eq!(
                reasoning_levels(&selection(provider, model), &live(Some(true))),
                None,
                "{model}"
            );
        }
    }

    #[test]
    fn gemini_reasoning_levels_cover_catalog_and_gemini_4_models() {
        let flash = reasoning_levels(
            &selection(Provider::Gemini, "gemini-3.8-flash"),
            &ModelMetadata::default(),
        )
        .expect("gemini-3.8-flash is listed");
        assert_eq!(flash.levels, [Low, Medium, High]);
        assert_eq!(flash.default, Some(Medium));

        let lite = reasoning_levels(
            &selection(Provider::Gemini, "gemini-3.5-flash-lite"),
            &ModelMetadata::default(),
        )
        .expect("gemini-3.5-flash-lite is listed");
        assert_eq!(lite.levels, [Minimal, Low, Medium, High]);
        assert_eq!(lite.default, Some(Minimal));

        let neon = reasoning_levels(
            &selection(Provider::Gemini, "gemini-4-neon"),
            &ModelMetadata::default(),
        )
        .expect("gemini-4-neon is listed");
        assert_eq!(neon.levels, [Low, Medium, High, XHigh]);
        assert_eq!(neon.default, Some(High));

        let carbon = reasoning_levels(
            &selection(Provider::Gemini, "gemini-4-carbon"),
            &ModelMetadata::default(),
        )
        .expect("gemini-4-carbon is listed");
        assert_eq!(carbon.levels, [Low, Medium, High]);
        assert_eq!(carbon.default, Some(Medium));
    }

    #[test]
    fn unlisted_gemini_4_models_use_their_family_levels_and_default() {
        for (id, efforts, default) in [
            ("gemini-4-carbon-preview", vec![Low, Medium, High], Medium),
            (
                "gemini-4-neon-preview",
                vec![Low, Medium, High, XHigh],
                High,
            ),
        ] {
            let model = selection(Provider::Gemini, id);
            assert!(catalog_entry(&model).is_none(), "{id} is now listed");

            let levels =
                reasoning_levels(&model, &ModelMetadata::default()).expect("family levels");

            assert_eq!(levels.levels, efforts, "{id}");
            assert_eq!(levels.default, Some(default), "{id}");
        }
    }

    #[test]
    fn live_thinking_controls_override_the_catalog() {
        let sonnet = selection(Provider::Anthropic, "claude-sonnet-5-5");
        let fable = selection(Provider::Anthropic, "claude-fable-5-3");
        let opus = selection(Provider::Anthropic, "claude-opus-5-5");

        let catalog = reasoning_levels(&sonnet, &live(None)).unwrap();
        let removed = reasoning_levels(&sonnet, &live(Some(false))).unwrap();
        let added = reasoning_levels(&fable, &live(Some(true))).unwrap();
        let refused = reasoning_levels(&opus, &live(Some(true))).unwrap();

        assert_eq!(catalog.levels.first(), Some(&Off));
        assert_eq!(catalog.default, Some(High));
        assert!(!removed.levels.contains(&Off));
        assert_eq!(added.levels.first(), Some(&Off));
        assert!(
            !refused.levels.contains(&Off),
            "Rig refuses Off where its catalog says thinking stays on"
        );
    }

    #[test]
    fn only_replies_send_an_accepted_effort() {
        let mut request = crate::responses::tests::request();
        request.selection = selection(Provider::OpenAi, "gpt-6-astra");
        let metadata = ModelMetadata::default();
        assert_eq!(reply_reasoning(&request, &metadata), None, "none chosen");

        request.effort = Some(XHigh);
        assert_eq!(reply_reasoning(&request, &metadata), Some(XHigh));

        request.effort = Some(Off);
        assert_eq!(
            reply_reasoning(&request, &metadata),
            None,
            "gpt-6-astra cannot turn thinking off"
        );

        request.effort = Some(XHigh);
        for purpose in [
            RequestPurpose::Summary,
            RequestPurpose::Suggestion,
            RequestPurpose::Title,
        ] {
            request.purpose = purpose;

            assert_eq!(reply_reasoning(&request, &metadata), None, "{purpose:?}");
        }
    }

    #[test]
    fn older_ids_walk_the_last_version_number_down() {
        assert_eq!(
            older_ids("claude-fable-5-2"),
            ["claude-fable-5-1", "claude-fable-5-0", "claude-fable-5"]
        );
        assert_eq!(
            older_ids("gpt-6.2-astra"),
            ["gpt-6.1-astra", "gpt-6.0-astra", "gpt-6-astra"]
        );
        assert!(
            !older_ids("gpt-6-astra").contains(&"gpt-astra".to_owned()),
            "a major version is never dropped"
        );
        assert!(older_ids("claude-opus-5-5-20260601").is_empty());
        assert!(older_ids("fixture-model").is_empty());
    }
}
