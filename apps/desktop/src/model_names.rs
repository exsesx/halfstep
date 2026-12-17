use std::borrow::Cow;

use halfstep_core::ModelSelection;

/// Uses saved provider metadata without changing the identifier sent to inference,
/// borrowing when no formatting is needed.
pub(crate) fn display_name_cow(selection: &ModelSelection) -> Cow<'_, str> {
    if let Some(name) = selection.display_name.as_deref().map(str::trim)
        && !name.is_empty()
        && name != selection.model
    {
        return Cow::Borrowed(name);
    }

    let id = selection
        .model
        .rsplit('/')
        .next()
        .unwrap_or(&selection.model);

    claude_name(id)
        .or_else(|| gpt_name(id))
        .or_else(|| gemini_name(id))
        .map(Cow::Owned)
        .unwrap_or(Cow::Borrowed(selection.model.as_str()))
}

/// Uses saved provider metadata without changing the identifier sent to inference.
pub(crate) fn display_name(selection: &ModelSelection) -> String {
    display_name_cow(selection).into_owned()
}

fn claude_name(id: &str) -> Option<String> {
    let mut parts = id.strip_prefix("claude-")?.split('-');
    let family = parts.next()?;
    let family = match family {
        "fable" => "Fable",
        "opus" => "Opus",
        "sonnet" => "Sonnet",
        "haiku" => "Haiku",
        "mythos" => "Mythos",
        _ => return None,
    };
    let mut version = Vec::new();
    for part in parts {
        if part.len() == 8 && part.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        if !part
            .split('.')
            .all(|segment| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        version.push(part);
    }

    (!version.is_empty()).then(|| format!("{family} {}", version.join(".")))
}

fn gpt_name(id: &str) -> Option<String> {
    let suffix = id.strip_prefix("gpt-")?;
    let mut parts = suffix.split('-');
    let version = parts.next()?;
    if !version
        .split('.')
        .all(|segment| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }

    let variant = match parts.next() {
        None => "",
        Some("sol") => " Sol",
        Some("astra") => " Astra",
        Some("terra") => " Terra",
        Some("luna") => " Luna",
        Some(_) => return None,
    };
    if parts.next().is_some() {
        return None;
    }

    Some(format!("GPT {version}{variant}"))
}

fn gemini_name(id: &str) -> Option<String> {
    let suffix = id.strip_prefix("gemini-")?;
    let mut parts = suffix.split('-');
    let version = parts.next()?;
    if !version
        .split('.')
        .all(|segment| !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }

    let variant = match (parts.next(), parts.next(), parts.next()) {
        (Some("argon"), None, None) => " Argon",
        (Some("carbon"), None, None) => " Carbon",
        (Some("neon"), None, None) => " Neon",
        (Some("hydrogen"), None, None) => " Hydrogen",
        (Some("pro"), None, None) => " Pro",
        (Some("pro"), Some("preview"), None) => " Pro Preview",
        (Some("flash"), None, None) => " Flash",
        (Some("flash"), Some("preview"), None) => " Flash Preview",
        (Some("flash"), Some("lite"), None) => " Flash-Lite",
        (Some("flash"), Some("lite"), Some("preview")) => " Flash-Lite Preview",
        _ => return None,
    };

    Some(format!("Gemini {version}{variant}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_claude_ids_and_snapshots_have_readable_names() {
        for (id, name) in [
            ("claude-fable-5-2", "Fable 5.2"),
            ("claude-sonnet-6-1-20270101", "Sonnet 6.1"),
            ("claude-haiku-5.5", "Haiku 5.5"),
        ] {
            assert_eq!(claude_name(id).as_deref(), Some(name));
        }
        assert_eq!(claude_name("claude-3-5-sonnet"), None);
    }

    #[test]
    fn provider_name_wins_and_empty_metadata_uses_the_legacy_fallback() {
        let mut selection = ModelSelection {
            model: "gpt-6.1-sol".into(),
            display_name: Some("  Provider's model name  ".into()),
            ..ModelSelection::default()
        };

        assert_eq!(display_name(&selection), "Provider's model name");

        for name in [
            None,
            Some(String::new()),
            Some("  ".into()),
            Some("gpt-6.1-sol".into()),
        ] {
            selection.display_name = name;

            assert_eq!(display_name(&selection), "GPT 6.1 Sol");
            assert_eq!(selection.model, "gpt-6.1-sol");
        }
    }

    #[test]
    fn fallback_keeps_numeric_versions_and_unrecognized_ids_intact() {
        for (id, expected) in [
            ("gpt-6.1-sol", "GPT 6.1 Sol"),
            ("gpt-6-astra", "GPT 6 Astra"),
            ("gpt-6.1-terra", "GPT 6.1 Terra"),
            ("gpt-6-luna", "GPT 6 Luna"),
            ("gpt-4.1", "GPT 4.1"),
            ("gpt-6.10-sol", "GPT 6.10 Sol"),
            ("gpt-6.1-sol-2026-11-01", "gpt-6.1-sol-2026-11-01"),
            ("gpt-6.1-unknown", "gpt-6.1-unknown"),
            ("gpt-.1-sol", "gpt-.1-sol"),
            ("gpt-4o", "gpt-4o"),
            ("openai/gpt-6.1-sol", "GPT 6.1 Sol"),
            ("claude-sonnet-4-6", "Sonnet 4.6"),
            ("gemini-4-neon", "Gemini 4 Neon"),
            ("gemini-3.8-flash", "Gemini 3.8 Flash"),
            ("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite"),
            ("google/gemini-3.1-pro-preview", "Gemini 3.1 Pro Preview"),
        ] {
            let selection = ModelSelection {
                model: id.into(),
                ..ModelSelection::default()
            };

            assert_eq!(display_name(&selection), expected, "fallback for {id}");
        }
    }
}
