//! Names a conversation from how it starts.
//!
//! A conversation is first named after its first typed line. Once its first reply
//! finishes, the connection's fast model, chosen by [`Backend::title_model`], writes a
//! short title from the opening messages; a failure or an unusable answer keeps the
//! first-line title. [`ChatEngine::regenerate_title`] asks again on request.
//!
//! [`Backend::title_model`]: crate::Backend::title_model
//! [`ChatEngine::regenerate_title`]: crate::ChatEngine::regenerate_title

use futures_util::StreamExt;

use crate::suggestion::head;
use crate::{
    BackendError, ChatRequest, ChatStream, ContextMessage, Message, ModelSelection, RequestPurpose,
    Role, RunId, SessionSnapshot, Speed, StreamEvent, WebAccess,
};

/// The longest title kept, so titles stay short in the conversation picker.
pub(crate) const TITLE_CHARACTER_LIMIT: usize = 60;

/// The longest title a user may give a conversation; longer names are cut.
pub const MAX_TITLE_CHARS: usize = 200;

/// The title of a conversation nothing has been sent to, which the first input replaces.
pub(crate) const UNTITLED: &str = "New conversation";

/// Instructions for the title request, sent as its only system message.
const INSTRUCTIONS: &str = "You name conversations between a user and an AI assistant. Read the start of the conversation and write a short title for it: two to six words naming its subject, in the language the user writes in, in sentence case. Write only the title, with no quotes, labels, markdown, or closing period.";

/// Opening messages read for a title: about two exchanges.
const OPENING_MESSAGES: usize = 4;

/// The most text kept from any one message. Openings carry the subject, so long
/// messages keep their start.
const MAX_ENTRY_BYTES: usize = 2 * 1024;

/// Received text after which reading stops, since the result would be discarded.
const MAX_READ_BYTES: usize = 512;

/// The longest answer still read as a title; longer is the model ignoring its brief.
const MAX_ANSWER_CHARS: usize = 2 * TITLE_CHARACTER_LIMIT;

/// Names a conversation after its first typed line, else its first attached text.
pub(crate) fn conversation_title(content: &str) -> String {
    let parts = crate::split_message(content);
    let typed = parts
        .typed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty());
    let title = typed
        .or_else(|| {
            parts
                .attachments
                .first()
                .map(|attachment| attachment.name.trim())
        })
        .unwrap_or("Image conversation");

    title.chars().take(TITLE_CHARACTER_LIMIT).collect()
}

/// The request for a title written by `selection`, or `None` before the user has
/// sent anything.
///
/// It sends the opening messages as one plain transcript: typed text, with attached
/// text and images named but not sent. Instructions and chat context are left out, as
/// are queued inputs no run has taken yet, since they can still be edited, withdrawn,
/// or bound to another connection.
pub(crate) fn title_request(
    session: &SessionSnapshot,
    selection: ModelSelection,
) -> Option<ChatRequest> {
    let unstarted = |message: &Message| {
        session
            .pending
            .iter()
            .any(|pending| pending.message_id == message.id)
            && !session
                .runs
                .iter()
                .any(|run| run.inputs().contains(&message.id))
    };
    let opening = session
        .messages
        .iter()
        .filter(|message| message.role != Role::System && !unstarted(message))
        .take(OPENING_MESSAGES)
        .collect::<Vec<_>>();

    if !opening.iter().any(|message| message.role == Role::User) {
        return None;
    }

    let transcript: String = opening.into_iter().map(entry).collect();

    Some(ChatRequest {
        session_id: session.id,
        run_id: RunId::new(),
        selection,
        messages: vec![
            ContextMessage {
                role: Role::System,
                content: INSTRUCTIONS.to_owned(),
                images: Vec::new(),
            },
            ContextMessage {
                role: Role::User,
                content: format!("Conversation:\n\n{transcript}Write its title."),
                images: Vec::new(),
            },
        ],
        purpose: RequestPurpose::Title,
        web: WebAccess::Off,
        speed: Speed::Standard,
    })
}

/// Reads a title stream and returns the cleaned title, or `None` when the model wrote
/// nothing usable. Dropping the stream cancels the request.
///
/// # Errors
/// Returns the stream's connection, provider, or protocol failure.
pub(crate) async fn read_title(mut stream: ChatStream) -> Result<Option<String>, BackendError> {
    let mut text = String::new();

    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::Web(_) | StreamEvent::Cited(_) => {}
            StreamEvent::Completed { .. } => break,
        }

        if text.len() > MAX_READ_BYTES {
            break;
        }
    }

    Ok(clean(&text))
}

/// The first line of `text` without labels, markdown, wrapping quotes, or a closing
/// period, cut to the title limit at a word boundary.
fn clean(text: &str) -> Option<String> {
    const WRAPPERS: &[char] = &[
        '"', '\'', '“', '”', '‘', '’', '«', '»', '`', '*', '_', '#', ' ',
    ];

    let line = text.trim().lines().next()?.trim();
    let line = ["Title:", "title:", "TITLE:"]
        .iter()
        .find_map(|label| line.strip_prefix(label))
        .unwrap_or(line);
    let line = line
        .trim_matches(WRAPPERS)
        .trim_end_matches(['.', ':'])
        .trim();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");

    if line.is_empty() || line.chars().count() > MAX_ANSWER_CHARS {
        return None;
    }

    Some(shorten(&line))
}

/// `title` cut to [`TITLE_CHARACTER_LIMIT`] characters, at the last whole word when
/// it is longer.
fn shorten(title: &str) -> String {
    if title.chars().count() <= TITLE_CHARACTER_LIMIT {
        return title.to_owned();
    }

    let cut: String = title.chars().take(TITLE_CHARACTER_LIMIT + 1).collect();
    let words = cut
        .rsplit_once(' ')
        .map_or(cut.as_str(), |(words, _)| words);

    words
        .chars()
        .take(TITLE_CHARACTER_LIMIT)
        .collect::<String>()
        .trim_end_matches([',', ';', ':', '-', ' '])
        .to_owned()
}

fn entry(message: &Message) -> String {
    let speaker = match message.role {
        Role::User => "User",
        Role::Assistant | Role::System => "Assistant",
    };
    let images = crate::describe_attachments(&message.images)
        .map(|attached| format!("[{attached} attached]\n"))
        .unwrap_or_default();
    let parts = crate::split_message(&message.content);
    let attached: String = parts
        .attachments
        .iter()
        .map(|attachment| format!("[{} attached]\n", attachment.name))
        .collect();

    format!(
        "{speaker}:\n{}\n{images}{attached}\n",
        head(parts.typed.trim(), MAX_ENTRY_BYTES)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MessageId, MessageStatus};

    fn message(role: Role, content: &str) -> Message {
        Message {
            id: MessageId::new(),
            role,
            content: content.to_owned(),
            status: MessageStatus::Complete,
            created_at_ms: 0,
            run_id: None,
            images: Vec::new(),
        }
    }

    fn session(messages: Vec<Message>) -> SessionSnapshot {
        let mut session = SessionSnapshot::new("Test".to_owned(), 0);
        session.messages = messages;

        session
    }

    #[test]
    fn first_line_titles_skip_attached_text_and_fall_back_to_its_name() {
        let with_question =
            crate::compose_message([("notes.md", "# Notes")], "\n  What changed?\n");
        let attachment_only = crate::compose_message([("notes.md", "# Notes")], "");

        assert_eq!(conversation_title(&with_question), "What changed?");
        assert_eq!(conversation_title(&attachment_only), "notes.md");
        assert_eq!(conversation_title(""), "Image conversation");
    }

    #[test]
    fn the_request_sends_the_opening_messages_with_attachments_named() {
        let pasted =
            crate::compose_message([("config.json", "SECRET-BODY")], "Why does this fail?");
        let mut image_question = message(Role::User, "And this one?");
        image_question.images.push(crate::ImageAttachment {
            id: crate::ImageId::new(),
            mime_type: "image/png".to_owned(),
            byte_len: 3,
            width: 1,
            height: 1,
            name: None,
            pages: None,
        });
        let conversation = session(vec![
            message(Role::User, &pasted),
            message(
                Role::Assistant,
                &format!("A missing comma.{}", "x".repeat(5_000)),
            ),
            image_question,
            message(Role::Assistant, "Same issue."),
            message(Role::User, "LATER-QUESTION"),
        ]);
        let selection = ModelSelection {
            model: "fast".to_owned(),
            ..ModelSelection::default()
        };

        let request = title_request(&conversation, selection.clone()).unwrap();

        assert_eq!(request.selection, selection);
        assert_eq!(request.purpose, RequestPurpose::Title);
        assert_eq!(request.web, WebAccess::Off);
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].content, INSTRUCTIONS);

        let transcript = &request.messages[1].content;
        assert!(
            transcript.starts_with(
                "Conversation:\n\nUser:\nWhy does this fail?\n[config.json attached]\n"
            )
        );
        assert!(transcript.contains("Assistant:\nA missing comma."));
        assert!(transcript.contains("User:\nAnd this one?\n[1 image attached]\n"));
        assert!(transcript.ends_with("Write its title."));
        assert!(
            !transcript.contains("SECRET-BODY"),
            "attached text is not sent"
        );
        assert!(
            !transcript.contains("LATER-QUESTION"),
            "only the opening is read"
        );
        assert!(transcript.len() < 3 * 1024, "{}", transcript.len());
        assert!(
            request
                .messages
                .iter()
                .all(|message| message.images.is_empty())
        );
    }

    #[test]
    fn nothing_is_requested_before_the_user_writes() {
        assert!(title_request(&session(Vec::new()), ModelSelection::default()).is_none());
    }

    #[test]
    fn cleaning_keeps_a_plain_short_title_or_nothing() {
        let long_words =
            "Planning a long weekend trip through the mountains of northern Italy by train";
        let ignored_brief = "word ".repeat(40);

        for (raw, cleaned) in [
            (
                "Debugging a JSON parse error",
                Some("Debugging a JSON parse error"),
            ),
            (
                "  \"Rust lifetimes explained.\"\nSome notes",
                Some("Rust lifetimes explained"),
            ),
            (
                "Title: **Kubernetes   ingress setup**",
                Some("Kubernetes ingress setup"),
            ),
            ("## Cargo workspace layout", Some("Cargo workspace layout")),
            ("Why is my build slow?", Some("Why is my build slow?")),
            (
                long_words,
                Some("Planning a long weekend trip through the mountains of"),
            ),
            ("", None),
            ("  \n \"\" ", None),
            (ignored_brief.as_str(), None),
        ] {
            assert_eq!(clean(raw).as_deref(), cleaned, "{raw:?}");
        }
    }

    #[test]
    fn shortened_titles_stay_within_the_limit() {
        let unbroken = "x".repeat(TITLE_CHARACTER_LIMIT + 20);

        assert_eq!(shorten(&unbroken).chars().count(), TITLE_CHARACTER_LIMIT);
        assert!(shorten(&"é ".repeat(50)).chars().count() <= TITLE_CHARACTER_LIMIT);
    }
}
