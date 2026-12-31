//! Predicts the user's next message from the end of a conversation.
//!
//! A suggestion request is built from stored history but never written back: no
//! run, message, or journal record exists for it. It goes to the connection and
//! account of the reply it follows; the application decides when to send it and
//! may pick a lighter model there.

use futures_util::StreamExt;

use crate::{
    BackendError, ChatRequest, ChatStream, ContextMessage, Message, MessageId, MessageStatus,
    Provider, RequestPurpose, Role, Run, RunId, RunStatus, SessionSnapshot, Speed, StreamEvent,
    WebAccess,
};

/// Instructions for the suggestion request, sent as its only system message.
const INSTRUCTIONS: &str = "You predict what the user will type next in a chat with an AI assistant. Read the conversation and write the single most likely next message from the user: a natural follow-up question, request, or reply, in the user's own voice, language, and style. The assistant's reply may be an email, reply, or message drafted for the user to send to someone else: never continue that exchange as the other person, and never write something addressed to the user; write what the user would next ask or tell the assistant. Keep it under 20 words. The assistant only replies in text: it reads what the user types, attaches, or shares from the screen, and may search the web. Never suggest asking it to make images, audio, video, or files, to run code, or to act in other apps or on the user's computer. Write only the message itself, with no quotes, labels, or explanation. If no follow-up is natural, write nothing.";

/// Most recent messages read for a suggestion: about four exchanges.
const RECENT_MESSAGES: usize = 8;

/// The most transcript text sent, about 4K tokens, so a suggestion stays cheap
/// however long the conversation is.
const MAX_TRANSCRIPT_BYTES: usize = 12 * 1024;

/// The most text kept from any one message or the summary. Long replies keep their
/// end, which is what the next message usually answers.
const MAX_ENTRY_BYTES: usize = 3 * 1024;

/// The longest suggestion shown. Longer output is the model ignoring its brief.
pub const MAX_SUGGESTION_CHARS: usize = 200;

/// Received text after which reading stops, since the result would be discarded.
const MAX_READ_BYTES: usize = 1024;

/// Frames the standing instructions and chat context as background. Both are written
/// for the assistant, but they say who the user is and who the replies are for, so a
/// reply drafted for the user to send is not mistaken for someone talking to them.
const BACKGROUND_PREAMBLE: &str = "\n\nThe user wrote the texts below for the assistant. Use them as background: who the user is, what they are doing in this chat, and who or what the assistant's replies are for. The message you write is still the user's own next message to the assistant. Rules in them about wording, punctuation, and formatting apply to the user's own writing too, so follow them; instructions about how the assistant should answer, such as length, structure, persona, or tools, do not apply to your message.";

const STANDING_INSTRUCTIONS_LABEL: &str =
    "\n\nThe user's standing instructions, for every conversation:\n\n";

const CHAT_CONTEXT_LABEL: &str = "\n\nThe user's chat context, for this conversation:\n\n";

/// The finished reply a suggestion would follow, when the conversation ends in one.
///
/// Suggestions are keyed to this message, so one is never shown after a later reply
/// or input.
#[must_use]
pub fn suggestion_anchor(session: &SessionSnapshot) -> Option<MessageId> {
    suggestion_origin(session).map(|(id, _)| id)
}

/// Identifies the reply and the provider whose connection a suggestion would use.
#[must_use]
pub fn suggestion_origin(session: &SessionSnapshot) -> Option<(MessageId, Provider)> {
    finished_reply(session).map(|(reply, run)| (reply.id, run.selection.provider))
}

/// The conversation's last message and the run that wrote it, when that is a
/// finished reply with nothing waiting after it.
fn finished_reply(session: &SessionSnapshot) -> Option<(&Message, &Run)> {
    let last = session.messages.last()?;
    let open = last.role != Role::Assistant
        || last.status != MessageStatus::Complete
        || !session.pending.is_empty()
        || session.compacting;
    if open {
        return None;
    }

    let run_id = last.run_id?;
    let run = session
        .runs
        .iter()
        .rfind(|run| run.id == run_id && run.status == RunStatus::Complete)?;

    Some((last, run))
}

/// The request predicting the user's next message, or `None` unless the conversation
/// ends in a finished reply (see [`suggestion_anchor`]).
///
/// It is addressed to the model, connection, and account that wrote that reply,
/// whatever is chosen for the next message, so conversation text never reaches
/// another provider or account before the user sends to it. It carries that
/// reply's credential revision when known, so a later credential replacement
/// cannot redirect it. The application may swap in a lighter model on that same
/// connection and account.
///
/// It carries the latest summary, if any, and the last few messages as one plain
/// transcript, without images. The user's standing `instructions` and the
/// conversation's chat context follow the system brief in full as background, so the
/// model knows who the user is and who the replies are for. When both are empty,
/// the brief is sent alone.
#[must_use]
pub fn next_message_request(session: &SessionSnapshot, instructions: &str) -> Option<ChatRequest> {
    let (_, reply) = finished_reply(session)?;

    let instructions = instructions.trim();
    let chat_context = session.chat_context.as_deref().map_or("", str::trim);
    let capacity = INSTRUCTIONS.len()
        + BACKGROUND_PREAMBLE.len()
        + STANDING_INSTRUCTIONS_LABEL.len()
        + instructions.len()
        + CHAT_CONTEXT_LABEL.len()
        + chat_context.len();
    let mut system = String::with_capacity(capacity);
    system.push_str(INSTRUCTIONS);

    if !instructions.is_empty() || !chat_context.is_empty() {
        system.push_str(BACKGROUND_PREAMBLE);
    }

    if !instructions.is_empty() {
        system.push_str(STANDING_INSTRUCTIONS_LABEL);
        system.push_str(instructions);
    }

    if !chat_context.is_empty() {
        system.push_str(CHAT_CONTEXT_LABEL);
        system.push_str(chat_context);
    }

    Some(ChatRequest {
        session_id: session.id,
        run_id: RunId::new(),
        selection: reply.selection.clone(),
        credential_id: reply.credential_id,
        messages: vec![
            ContextMessage {
                role: Role::System,
                content: system,
                images: Vec::new(),
            },
            ContextMessage {
                role: Role::User,
                content: transcript(session),
                images: Vec::new(),
            },
        ],
        purpose: RequestPurpose::Suggestion,
        web: WebAccess::Off,
        speed: Speed::Standard,
        effort: None,
    })
}

/// Reads a suggestion stream and returns the cleaned suggestion, or `None` when the
/// model wrote nothing usable.
///
/// Reading stops early once the text is too long to show; dropping the stream
/// cancels the request.
///
/// # Errors
/// Returns the stream's connection, provider, or protocol failure.
pub async fn read_suggestion(stream: ChatStream) -> Result<Option<String>, BackendError> {
    let text = read_capped(stream, MAX_READ_BYTES).await?;

    Ok(clean(&text))
}

/// Stops after the first delta that takes the response past the byte limit.
pub(crate) async fn read_capped(
    mut stream: ChatStream,
    limit: usize,
) -> Result<String, BackendError> {
    let mut text = String::new();

    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(delta) => text.push_str(&delta),
            StreamEvent::Web(_) | StreamEvent::Cited(_) => {}
            StreamEvent::Completed { .. } => break,
        }

        if text.len() > limit {
            break;
        }
    }

    Ok(text)
}

/// The first line of `text` without labels or wrapping quotes, if it is short enough.
fn clean(text: &str) -> Option<String> {
    const QUOTES: &[char] = &['"', '\'', '“', '”', '‘', '’', '«', '»', '`'];

    let line = text.trim().lines().next()?.trim();
    let line = line
        .strip_prefix("User:")
        .or_else(|| line.strip_prefix("user:"))
        .unwrap_or(line)
        .trim()
        .trim_matches(QUOTES)
        .trim();
    let line = join_words(line);

    let usable = !line.is_empty() && line.chars().count() <= MAX_SUGGESTION_CHARS;

    usable.then_some(line)
}

/// The words of `text` joined by single spaces, with none before closing
/// punctuation: models sometimes write "a screenshot ?", which also lets the mark
/// wrap onto a line of its own.
fn join_words(text: &str) -> String {
    const CLOSING: &[char] = &[
        '?', '!', '.', ',', ';', ':', ')', ']', '}', '…', '”', '’', '»',
    ];

    let mut line = String::with_capacity(text.len());

    for word in text.split_whitespace() {
        if !line.is_empty() && !word.starts_with(CLOSING) {
            line.push(' ');
        }
        line.push_str(word);
    }

    line
}

fn transcript(session: &SessionSnapshot) -> String {
    let recent = session
        .messages
        .iter()
        .filter(|message| message.role != Role::System)
        .rev()
        .take(RECENT_MESSAGES);
    let mut entries = Vec::new();
    let mut bytes = 0;

    for message in recent {
        let entry = entry(message);
        if bytes + entry.len() > MAX_TRANSCRIPT_BYTES && !entries.is_empty() {
            break;
        }

        bytes += entry.len();
        entries.push(entry);
    }
    entries.reverse();

    let summary = session.compactions.last().map(|compaction| {
        format!(
            "Summary of earlier messages:\n{}\n\n",
            head(&compaction.summary, MAX_ENTRY_BYTES)
        )
    });

    format!(
        "{}Conversation:\n\n{}\nWrite the user's next message.",
        summary.unwrap_or_default(),
        entries.concat()
    )
}

fn entry(message: &Message) -> String {
    transcript_entry(message, |text| tail(text, MAX_ENTRY_BYTES))
}

/// Formats a title or suggestion prompt entry without including attachment contents.
pub(crate) fn transcript_entry(message: &Message, excerpt: impl FnOnce(&str) -> &str) -> String {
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

    format!("{speaker}:\n{}\n{images}{attached}\n", excerpt(parts.typed))
}

/// At most `limit` bytes from the start of `text`, cut at a character boundary.
pub(crate) fn head(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

/// At most `limit` bytes from the end of `text`, cut at a character boundary.
fn tail(text: &str, limit: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(limit))..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContextManifest, ModelSelection, PendingInput, Provider};

    fn message(role: Role, content: &str, run_id: Option<RunId>) -> Message {
        Message {
            id: MessageId::new(),
            role,
            content: content.to_owned(),
            status: MessageStatus::Complete,
            created_at_ms: 0,
            run_id,
            images: Vec::new(),
        }
    }

    /// A conversation of `exchanges` finished question-and-answer pairs.
    fn conversation(exchanges: &[(&str, &str)]) -> SessionSnapshot {
        let mut session = SessionSnapshot::new("Test".to_owned(), 0);
        for (question, answer) in exchanges {
            let run_id = RunId::new();
            let input = message(Role::User, question, None);
            let reply = message(Role::Assistant, answer, Some(run_id));
            session.runs.push(Run {
                id: run_id,
                input_id: input.id,
                input_ids: Vec::new(),
                assistant_id: reply.id,
                selection: ModelSelection::default(),
                credential_id: None,
                status: RunStatus::Complete,
                error: None,
                failure: None,
                sources: Vec::new(),
                web_activity: None,
                context: ContextManifest {
                    message_count: 0,
                    working_state_sources: Vec::new(),
                    utf8_bytes: 0,
                    budget_bytes: 0,
                    resumed_partial: false,
                    image_count: 0,
                    image_bytes: 0,
                    image_budget_bytes: 0,
                    summarized_through: None,
                    instructions_bytes: 0,
                    chat_context_bytes: 0,
                },
            });
            session.messages.push(input);
            session.messages.push(reply);
        }

        session
    }

    #[test]
    fn only_a_finished_last_reply_anchors_a_suggestion() {
        let mut session = conversation(&[("Hi", "Hello")]);
        let reply = session.messages[1].id;
        assert_eq!(suggestion_anchor(&session), Some(reply));

        session.runs[0].status = RunStatus::Stopped;
        assert_eq!(suggestion_anchor(&session), None, "stopped reply");
        session.runs[0].status = RunStatus::Complete;

        session.pending.push(PendingInput {
            message_id: MessageId::new(),
            selection: ModelSelection::default(),
        });
        assert_eq!(suggestion_anchor(&session), None, "queued input waits");
        session.pending.clear();

        session.messages.push(message(Role::User, "Next", None));
        assert_eq!(suggestion_anchor(&session), None, "unanswered input");

        assert!(suggestion_anchor(&SessionSnapshot::new("Empty".to_owned(), 0)).is_none());
    }

    #[test]
    fn the_request_sends_recent_messages_and_the_summary_as_one_transcript() {
        let exchanges: Vec<(String, String)> = (0..6)
            .map(|index| (format!("question {index}"), format!("answer {index}")))
            .collect();
        let borrowed: Vec<(&str, &str)> = exchanges
            .iter()
            .map(|(question, answer)| (question.as_str(), answer.as_str()))
            .collect();
        let mut session = conversation(&borrowed);
        session.compactions.push(crate::Compaction {
            through_run: session.runs[0].id,
            message_ids: Vec::new(),
            summary: "They are planning a trip.".to_owned(),
            selection: ModelSelection::default(),
            created_at_ms: 0,
            source_bytes: 0,
        });
        let request = next_message_request(&session, "").unwrap();

        assert_eq!(request.selection, ModelSelection::default());
        assert_eq!(request.session_id, session.id);
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].role, Role::System);
        let transcript = &request.messages[1].content;
        assert!(transcript.starts_with("Summary of earlier messages:\nThey are planning a trip."));
        assert!(
            !transcript.contains("question 1\n"),
            "older than four exchanges"
        );
        assert!(transcript.contains("User:\nquestion 2\n"));
        assert!(transcript.contains("Assistant:\nanswer 5\n"));
        assert!(transcript.ends_with("Write the user's next message."));
    }

    #[test]
    fn the_request_goes_where_the_reply_came_from() {
        let mut session = conversation(&[("question", "answer"), ("again", "and again")]);
        let reply = ModelSelection {
            provider: Provider::ChatGpt,
            model: "gpt-6.1-sol".to_owned(),
            display_name: None,
            account_id: Some("account-a".to_owned()),
        };
        session.runs[0].selection = ModelSelection {
            provider: Provider::OpenRouter,
            model: "earlier".to_owned(),
            ..ModelSelection::default()
        };
        session.runs[1].selection = reply.clone();

        let request = next_message_request(&session, "").unwrap();

        assert_eq!(
            request.selection, reply,
            "the last reply's run, not an earlier one"
        );
    }

    #[test]
    fn without_instructions_or_chat_context_the_brief_is_sent_alone() {
        let mut session = conversation(&[("question", "answer")]);
        let bare = next_message_request(&session, "").unwrap();

        session.chat_context = Some(" \n\t ".to_owned());
        let blank = next_message_request(&session, "  ").unwrap();

        assert_eq!(bare.messages[0].content, INSTRUCTIONS);
        assert_eq!(
            blank.messages[0].content, INSTRUCTIONS,
            "whitespace is empty"
        );
    }

    #[test]
    fn instructions_and_chat_context_are_sent_as_background_in_reply_order() {
        let mut session = conversation(&[("intro", "Hi Alex, I'm Sam.")]);
        let instructions_only = next_message_request(&session, "Never use em dashes.").unwrap();

        session.chat_context =
            Some("  I am Sam, migrating a Go service to Postgres 17.\n".to_owned());
        let both = next_message_request(&session, "Never use em dashes.").unwrap();
        let context_only = next_message_request(&session, "").unwrap();

        let system = &instructions_only.messages[0].content;
        assert!(system.starts_with(&format!("{INSTRUCTIONS}{BACKGROUND_PREAMBLE}")));
        assert!(system.ends_with(&format!(
            "{STANDING_INSTRUCTIONS_LABEL}Never use em dashes."
        )));
        assert!(!system.contains(CHAT_CONTEXT_LABEL));

        let system = &context_only.messages[0].content;
        assert!(system.starts_with(&format!("{INSTRUCTIONS}{BACKGROUND_PREAMBLE}")));
        assert!(system.ends_with(&format!(
            "{CHAT_CONTEXT_LABEL}I am Sam, migrating a Go service to Postgres 17."
        )));
        assert!(!system.contains(STANDING_INSTRUCTIONS_LABEL));

        let system = &both.messages[0].content;
        assert_eq!(
            *system,
            format!(
                "{INSTRUCTIONS}{BACKGROUND_PREAMBLE}{STANDING_INSTRUCTIONS_LABEL}Never use em dashes.{CHAT_CONTEXT_LABEL}I am Sam, migrating a Go service to Postgres 17."
            ),
            "instructions come before chat context, as in a reply"
        );
        assert_eq!(both.messages.len(), 2);
        assert!(!both.messages[1].content.contains("migrating a Go service"));
    }

    #[test]
    fn whitespace_chat_context_adds_no_block() {
        let mut session = conversation(&[("question", "answer")]);
        let without = next_message_request(&session, "Never use em dashes.").unwrap();

        session.chat_context = Some("   \n".to_owned());
        let blank = next_message_request(&session, "Never use em dashes.").unwrap();

        assert_eq!(blank.messages[0].content, without.messages[0].content);
        assert!(!blank.messages[0].content.contains(CHAT_CONTEXT_LABEL));
    }

    #[test]
    fn long_background_texts_are_sent_in_full() {
        let mut session = conversation(&[("question", "answer")]);
        session.chat_context = Some(format!("I am Sam. {}CONTEXT-TAIL", "y".repeat(30_000)));
        let instructions = format!(
            "Never use em dashes. {}INSTRUCTIONS-TAIL",
            "x".repeat(30_000)
        );

        let request = next_message_request(&session, &instructions).unwrap();

        let system = &request.messages[0].content;
        assert!(system.contains("INSTRUCTIONS-TAIL"));
        assert!(system.contains("CONTEXT-TAIL"));
    }

    #[tokio::test]
    async fn title_and_suggestion_keep_the_delta_that_crosses_their_byte_limit() {
        fn stream(padding: usize) -> ChatStream {
            Box::pin(futures_util::stream::iter([
                Ok(StreamEvent::TextDelta("\u{a0}".repeat(padding))),
                Ok(StreamEvent::TextDelta("Next".to_owned())),
                Err(BackendError::new(crate::FailureKind::Other, "late error")),
            ]))
        }

        let title = crate::title::read_title(stream(256)).await.unwrap();
        assert_eq!(title.as_deref(), Some("Next"));
        assert!(read_suggestion(stream(256)).await.is_err());

        let suggestion = read_suggestion(stream(512)).await.unwrap();
        assert_eq!(suggestion.as_deref(), Some("Next"));
    }

    #[test]
    fn long_messages_keep_their_end_and_the_transcript_stays_small() {
        let long = format!("{}the end  ", "x".repeat(20_000));
        let session = conversation(&[("a", &long), ("b", &long), ("c", &long), ("d", &long)]);

        let request = next_message_request(&session, "").unwrap();
        let transcript = &request.messages[1].content;

        assert!(
            transcript.len() <= MAX_TRANSCRIPT_BYTES + 1024,
            "{}",
            transcript.len()
        );
        assert!(transcript.contains("the end  \n"));
        assert!(transcript.contains("User:\nd\n"));
    }

    #[test]
    fn cleaning_keeps_one_plain_line_or_nothing() {
        let overlong = "word ".repeat(60);

        for (raw, cleaned) in [
            (
                "  \"Can you also add a test?\"\nIt would help.",
                Some("Can you also add a test?"),
            ),
            ("User: “thanks,   that works”", Some("thanks, that works")),
            (
                "Should I check it if I send you a screenshot ?",
                Some("Should I check it if I send you a screenshot?"),
            ),
            (
                "Yes , and the tests (too ) !",
                Some("Yes, and the tests (too)!"),
            ),
            ("", None),
            ("  \n \"\" ", None),
            (overlong.as_str(), None),
        ] {
            assert_eq!(clean(raw).as_deref(), cleaned, "{raw:?}");
        }
    }

    #[test]
    fn cuts_land_on_character_boundaries() {
        let text = "aé".repeat(10);

        assert!(head(&text, 4).len() <= 4);
        assert!(tail(&text, 4).len() <= 4);
        assert!(text.starts_with(head(&text, 4)));
        assert!(text.ends_with(tail(&text, 4)));
    }

    #[test]
    fn attached_text_is_named_not_quoted() {
        let content = crate::compose_message([("notes.md", "SECRET-BODY")], "Sum it up");

        let text = entry(&message(Role::User, &content, None));

        assert_eq!(text, "User:\nSum it up\n[notes.md attached]\n\n");
    }
}
