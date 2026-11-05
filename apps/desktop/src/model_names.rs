use halfstep_core::ModelSelection;

/// Uses saved provider metadata without changing the identifier sent to inference.
pub(crate) fn display_name(selection: &ModelSelection) -> String {
    if let Some(name) = selection.display_name.as_deref().map(str::trim)
        && !name.is_empty()
        && name != selection.model
    {
        return name.to_owned();
    }

    gpt_name(&selection.model).unwrap_or_else(|| selection.model.clone())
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

#[cfg(test)]
mod tests {
    use super::*;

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
            ("openai/gpt-6.1-sol", "openai/gpt-6.1-sol"),
            ("claude-sonnet-4-6", "claude-sonnet-4-6"),
        ] {
            let selection = ModelSelection {
                model: id.into(),
                ..ModelSelection::default()
            };

            assert_eq!(display_name(&selection), expected, "fallback for {id}");
        }
    }
}
