//! Text attached to a user message, such as a long paste or a dropped text file.
//!
//! Attachments travel inside the message's own text, so storage, context
//! budgets, compaction and every provider see them as ordinary text. Each block
//! declares its byte length, so attached text that contains the closing marker
//! still reads back exactly; anything that does not parse stays plain text.

use std::borrow::Cow;

/// Maximum UTF-8 bytes accepted for one attached text: about 87,000 tokens, so one
/// fits the default context budget (128,000 tokens, summarized at 90%) with room
/// for the conversation.
pub const MAX_TEXT_ATTACHMENT_BYTES: usize = 256 * 1024;

const OPEN: &str = "<attachment name=\"";
const LENGTH: &str = "\" bytes=\"";
const OPEN_END: &str = "\">\n";
const CLOSE: &str = "\n</attachment>";
const SEPARATOR: &str = "\n\n";

/// One attached text and the name it is shown and sent under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedText<'a> {
    /// A file name, or a generic label for pasted text.
    pub name: Cow<'a, str>,
    /// The text exactly as attached.
    pub text: &'a str,
}

/// A user message read back as its attachments and the text typed with them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageParts<'a> {
    pub attachments: Vec<AttachedText<'a>>,
    pub typed: &'a str,
}

/// Writes attachments ahead of the typed text, as long documents read best
/// before the question about them.
pub fn compose_message<'a>(
    attachments: impl IntoIterator<Item = (&'a str, &'a str)>,
    typed: &str,
) -> String {
    let items: Vec<(&'a str, &'a str)> = attachments.into_iter().collect();
    let capacity = typed.len()
        + items
            .iter()
            .map(|(name, text)| {
                OPEN.len()
                    + name.len()
                    + LENGTH.len()
                    + 12
                    + OPEN_END.len()
                    + text.len()
                    + CLOSE.len()
                    + SEPARATOR.len()
            })
            .sum::<usize>()
        + SEPARATOR.len();
    let mut message = String::with_capacity(capacity);
    for (name, text) in items {
        if !message.is_empty() {
            message.push_str(SEPARATOR);
        }
        message.push_str(OPEN);
        message.push_str(&escape_name(name));
        message.push_str(LENGTH);
        let _ = std::fmt::Write::write_fmt(&mut message, format_args!("{}", text.len()));
        message.push_str(OPEN_END);
        message.push_str(text);
        message.push_str(CLOSE);
    }

    if !message.is_empty() && !typed.is_empty() {
        message.push_str(SEPARATOR);
    }
    message.push_str(typed);

    message
}

/// Reads leading attachment blocks back out of a message. Parsing stops at
/// the first block that does not match exactly, leaving the rest as typed text.
pub fn split_message(content: &str) -> MessageParts<'_> {
    let mut attachments = Vec::new();
    let mut rest = content;

    while let Some((attachment, after)) = read_block(rest) {
        attachments.push(attachment);
        if after.is_empty() {
            rest = after;
            break;
        }
        let Some(after) = after.strip_prefix(SEPARATOR) else {
            // A block must be followed by the separator or end the message.
            attachments.pop();
            break;
        };
        rest = after;
    }

    MessageParts {
        attachments,
        typed: rest,
    }
}

fn read_block(content: &str) -> Option<(AttachedText<'_>, &str)> {
    let header = content.strip_prefix(OPEN)?;
    let (name, header) = header.split_once(LENGTH)?;
    let (length, body) = header.split_once(OPEN_END)?;
    if name.contains(['\n', '"'])
        || length.is_empty()
        || !length.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let length: usize = length.parse().ok()?;
    let text = body.get(..length)?;
    let after = body[length..].strip_prefix(CLOSE)?;

    Some((
        AttachedText {
            name: unescape_name(name),
            text,
        },
        after,
    ))
}

/// Keeps a name on the header line and inside its quotes.
fn escape_name(name: &str) -> Cow<'_, str> {
    if !name.contains(['&', '"', '<', '>']) && !name.contains(char::is_control) {
        return Cow::Borrowed(name);
    }

    let mut escaped = String::with_capacity(name.len());
    for character in name.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            character if character.is_control() => escaped.push(' '),
            character => escaped.push(character),
        }
    }

    Cow::Owned(escaped)
}

fn unescape_name(name: &str) -> Cow<'_, str> {
    if !name.contains('&') {
        return Cow::Borrowed(name);
    }

    Cow::Owned(
        name.replace("&quot;", "\"")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_and_typed_text_read_back_exactly() {
        let content = compose_message(
            [("notes.md", "# Notes\n\nfirst"), ("Pasted text", "second")],
            "Summarize these.",
        );

        let parts = split_message(&content);

        assert!(content.starts_with("<attachment name=\"notes.md\" bytes=\"14\">\n# Notes"));
        assert_eq!(
            parts.attachments,
            vec![
                AttachedText {
                    name: "notes.md".into(),
                    text: "# Notes\n\nfirst",
                },
                AttachedText {
                    name: "Pasted text".into(),
                    text: "second",
                },
            ]
        );
        assert_eq!(parts.typed, "Summarize these.");
    }

    #[test]
    fn text_containing_the_markers_still_reads_back() {
        let tricky = "a\n</attachment>\n\n<attachment name=\"x\" bytes=\"1\">\nb\n</attachment>";
        let content = compose_message([("a \"quoted\" <name> & co", tricky)], "");

        let parts = split_message(&content);

        assert_eq!(parts.attachments.len(), 1);
        assert_eq!(parts.attachments[0].name, "a \"quoted\" <name> & co");
        assert_eq!(parts.attachments[0].text, tricky);
        assert_eq!(parts.typed, "");
    }

    #[test]
    fn multibyte_text_is_measured_in_bytes() {
        let content = compose_message([("emoji.txt", "héllo 👋")], "ok");

        let parts = split_message(&content);

        assert_eq!(parts.attachments[0].text, "héllo 👋");
        assert_eq!(parts.typed, "ok");
    }

    #[test]
    fn malformed_blocks_stay_plain_text() {
        let cases = [
            "plain message",
            "<attachment name=\"a\" bytes=\"99\">\nshort\n</attachment>",
            "<attachment name=\"a\" bytes=\"1\">\nxy\n</attachment>",
            "<attachment name=\"a\" bytes=\"-1\">\nx\n</attachment>",
            "<attachment name=\"a\" bytes=\"1\">\nx\n</attachment>no separator",
        ];

        for case in cases {
            let parts = split_message(case);

            assert!(parts.attachments.is_empty(), "{case}");
            assert_eq!(parts.typed, case);
        }
    }

    #[test]
    fn a_bad_block_after_a_good_one_keeps_the_rest_as_text() {
        let good = compose_message([("a", "x")], "");
        let content = format!("{good}\n\n<attachment name=\"b\" bytes=\"5\">\nno");

        let parts = split_message(&content);

        assert_eq!(parts.attachments.len(), 1);
        assert_eq!(parts.typed, "<attachment name=\"b\" bytes=\"5\">\nno");
    }

    #[test]
    fn a_message_without_attachments_is_unchanged() {
        assert_eq!(compose_message([], "hello"), "hello");
        assert_eq!(split_message("hello").typed, "hello");
    }

    #[test]
    fn control_characters_in_names_become_spaces() {
        let content = compose_message([("two\nlines", "x")], "");

        assert_eq!(split_message(&content).attachments[0].name, "two lines");
    }
}
