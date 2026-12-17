//! Summarizes the oldest exchanges so a long conversation keeps fitting its text budget.
//!
//! Compaction never deletes history. The original messages stay in the snapshot, the
//! journal, and exports; only future requests replace them with the model-written
//! summary. Selection here is pure so the worker and the usage readout agree.

use crate::{
    ContextMessage, MAX_CONTEXT_IMAGE_BYTES, Message, MessageId, MessageStatus, Role, RunId,
};

/// Instructions for the summarizing request, sent as the only system message.
pub(crate) const INSTRUCTIONS: &str = "You compact a conversation between a user and an AI assistant so it can continue within a limited context window. The transcript you receive will be replaced by your summary in every future request, so anything you omit is no longer available to the assistant.

Write a faithful, compact summary for the assistant to continue from. Preserve:
- the user's goals, requests, and constraints, and how they changed;
- decisions and conclusions reached, with their reasons;
- exact facts, numbers, names, file paths, commands, code identifiers, and quoted text the conversation depends on;
- the user's stated preferences about tone, format, and approach;
- questions still open and work still unfinished.

Omit pleasantries and repetition. Do not answer, continue, or comment on the conversation. Do not invent anything that is not in the transcript. Write in the conversation's language, as concise Markdown, in at most about 1,500 words.";

/// Introduces the summary in future requests, so the model knows it is not verbatim history.
pub(crate) const SUMMARY_PREAMBLE: &str = "Summary of the earlier part of this conversation, written automatically when the conversation reached its context limit. The original messages remain in the user's local history but are not included in this request.\n\n";

/// Most recent exchanges kept verbatim use at most this fraction of the text budget.
const RECENT_DIVISOR: usize = 4;

/// A summary may use at most this fraction of the text budget, and so always frees space.
const SUMMARY_DIVISOR: usize = 8;

/// The longest summary kept, whatever the model's window: well above the roughly
/// 1,500 words the instructions ask for, and within every supported reply limit.
const MAX_SUMMARY_BYTES: usize = 32 * 1024;

/// The most summary text kept for a request budget of `budget` bytes.
pub(crate) fn summary_limit(budget: usize) -> usize {
    (budget / SUMMARY_DIVISOR).min(MAX_SUMMARY_BYTES)
}

/// One run's newly sent inputs and its reply, as they appear in a normal request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Exchange<'session> {
    pub run_id: RunId,
    pub messages: Vec<&'session Message>,
    /// False while any of its inputs is still pending, so resumption keeps its partials.
    pub compactable: bool,
    /// UTF-8 bytes these messages add to a normal request, including request-only notes.
    pub request_bytes: usize,
    /// Encoded image bytes these messages replay in a normal request.
    pub image_bytes: usize,
}

impl Exchange<'_> {
    fn transcript_bytes(&self) -> usize {
        self.messages
            .iter()
            .map(|message| entry_bytes(message))
            .sum()
    }
}

/// A summarizing request and what its summary will stand in for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Prepared {
    pub messages: Vec<ContextMessage>,
    pub through_run: RunId,
    pub message_ids: Vec<MessageId>,
    pub source_bytes: usize,
}

/// Plans a summary when the next request is over budget and summarizing can bring it under.
///
/// `load` (text bytes plus image tokens in byte terms) and `image_bytes` measure the whole next request; `prior` is the
/// summary it already carries, sent with `prior_bytes` of framing and text. Returns
/// `None` when the request fits, or when even summarizing every eligible exchange
/// would leave it over budget, such as a single oversized input.
pub(crate) fn prepare(
    exchanges: &[Exchange<'_>],
    prior: Option<&str>,
    prior_bytes: usize,
    load: usize,
    image_bytes: usize,
    budget: usize,
) -> Option<Prepared> {
    if load <= budget && image_bytes <= MAX_CONTEXT_IMAGE_BYTES {
        return None;
    }

    let eligible = || exchanges.iter().take_while(|exchange| exchange.compactable);
    let eligible_text: usize = eligible().map(|exchange| exchange.request_bytes).sum();
    let eligible_images: usize = eligible().map(|exchange| exchange.image_bytes).sum();
    let remaining_text = load
        .saturating_sub(eligible_text)
        .saturating_sub(prior_bytes)
        .saturating_add(SUMMARY_PREAMBLE.len() + summary_limit(budget));

    if remaining_text > budget
        || image_bytes.saturating_sub(eligible_images) > MAX_CONTEXT_IMAGE_BYTES
    {
        return None;
    }

    let count = select(exchanges, prior, budget)?;
    let selected = &exchanges[..count];
    let messages = request(selected, prior);
    let source_bytes = messages.iter().map(|message| message.content.len()).sum();

    Some(Prepared {
        messages,
        through_run: selected[count - 1].run_id,
        message_ids: selected
            .iter()
            .flat_map(|exchange| &exchange.messages)
            .map(|message| message.id)
            .collect(),
        source_bytes,
    })
}

/// How many leading exchanges to summarize, or `None` when summarizing cannot help.
///
/// Keeps a recent tail verbatim when the remaining exchanges can absorb the
/// summary, and never selects more than one summarizing request can carry.
pub(crate) fn select(
    exchanges: &[Exchange<'_>],
    prior: Option<&str>,
    budget: usize,
) -> Option<usize> {
    let compactable = exchanges
        .iter()
        .take_while(|exchange| exchange.compactable)
        .count();
    let mut recent_bytes = 0usize;
    let recent = exchanges[..compactable]
        .iter()
        .rev()
        .take_while(|exchange| {
            recent_bytes = recent_bytes.saturating_add(exchange.transcript_bytes());

            recent_bytes <= budget / RECENT_DIVISOR
        })
        .count();
    let candidates = match compactable - recent {
        0 => compactable,
        older => older,
    };
    let mut request_bytes = INSTRUCTIONS.len() + transcript_header_bytes(prior);
    let mut selected = 0;

    for exchange in &exchanges[..candidates] {
        request_bytes = request_bytes.saturating_add(exchange.transcript_bytes());

        if request_bytes > budget {
            break;
        }

        selected += 1;
    }

    (selected > 0).then_some(selected)
}

/// The summarizing request: instructions plus the earlier summary and transcript as user text.
///
/// The transcript is quoted inside one user message so the model reads it as
/// material to summarize rather than a conversation to continue.
pub(crate) fn request(exchanges: &[Exchange<'_>], prior: Option<&str>) -> Vec<ContextMessage> {
    let capacity = transcript_header_bytes(prior)
        + exchanges
            .iter()
            .map(Exchange::transcript_bytes)
            .sum::<usize>();
    let mut transcript = String::with_capacity(capacity);
    push_transcript_header(&mut transcript, prior);

    for message in exchanges.iter().flat_map(|exchange| &exchange.messages) {
        push_entry(&mut transcript, message);
    }

    vec![
        ContextMessage {
            role: Role::System,
            content: INSTRUCTIONS.to_owned(),
            images: Vec::new(),
        },
        ContextMessage {
            role: Role::User,
            content: transcript,
            images: Vec::new(),
        },
    ]
}

/// Cuts an over-long summary at a character boundary and says that it was cut.
pub(crate) fn bounded_summary(mut summary: String, budget: usize) -> String {
    const MARKER: &str = "\n\n[Summary truncated at its size limit.]";
    let limit = summary_limit(budget).saturating_sub(MARKER.len());

    if summary.len() <= limit {
        return summary;
    }

    summary.truncate(summary.floor_char_boundary(limit));
    summary.push_str(MARKER);

    summary
}

const PRIOR_PREFIX: &str = "Summary of everything before this transcript:\n\n";
const PRIOR_SUFFIX: &str = "\n\nTranscript to fold into the summary:\n\n";
const PLAIN_HEADER: &str = "Transcript to summarize:\n\n";
const INTERRUPTED_LINE: &str = "[This reply was interrupted before it finished.]\n";

fn transcript_header_bytes(prior: Option<&str>) -> usize {
    match prior {
        Some(summary) => PRIOR_PREFIX.len() + summary.len() + PRIOR_SUFFIX.len(),
        None => PLAIN_HEADER.len(),
    }
}

fn push_transcript_header(out: &mut String, prior: Option<&str>) {
    match prior {
        Some(summary) => {
            out.push_str(PRIOR_PREFIX);
            out.push_str(summary);
            out.push_str(PRIOR_SUFFIX);
        }
        None => out.push_str(PLAIN_HEADER),
    }
}

fn speaker(role: Role) -> &'static str {
    match role {
        Role::User => "User",
        Role::Assistant => "Assistant",
        Role::System => "Application",
    }
}

fn entry_bytes(message: &Message) -> usize {
    let mut bytes = speaker(message.role).len() + 2 + message.content.len() + 1 + 1;

    if let Some(attached) = crate::describe_attachments(&message.images) {
        bytes += attached.len() + "[] attached\n".len();
    }

    if message.role == Role::Assistant && message.status != MessageStatus::Complete {
        bytes += INTERRUPTED_LINE.len();
    }

    bytes
}

fn push_entry(out: &mut String, message: &Message) {
    out.push_str(speaker(message.role));
    out.push_str(":\n");
    out.push_str(&message.content);
    out.push('\n');

    if let Some(attached) = crate::describe_attachments(&message.images) {
        out.push('[');
        out.push_str(&attached);
        out.push_str(" attached]\n");
    }

    if message.role == Role::Assistant && message.status != MessageStatus::Complete {
        out.push_str(INTERRUPTED_LINE);
    }

    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn exchanges(messages: &[Message], pending_from: usize) -> Vec<Exchange<'_>> {
        messages
            .chunks(2)
            .enumerate()
            .map(|(index, pair)| Exchange {
                run_id: RunId::new(),
                messages: pair.iter().collect(),
                compactable: index < pending_from,
                request_bytes: pair.iter().map(|message| message.content.len()).sum(),
                image_bytes: 0,
            })
            .collect()
    }

    #[test]
    fn keeps_a_recent_tail_and_never_selects_pending_work() {
        let text = "x".repeat(1_000);
        let messages: Vec<Message> = (0..10)
            .map(|index| {
                message(
                    if index % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    &text,
                )
            })
            .collect();
        let exchanges = exchanges(&messages, 4);

        let selected = select(&exchanges, None, 8 * 1024).expect("older exchanges fit");

        assert_eq!(
            selected, 3,
            "the newest compactable exchange stays verbatim"
        );
        assert!(
            exchanges[selected..]
                .iter()
                .any(|exchange| !exchange.compactable)
        );
    }

    #[test]
    fn compacts_the_tail_when_nothing_older_exists() {
        let messages = [
            message(Role::User, "first"),
            message(Role::Assistant, "reply"),
        ];
        let exchanges = exchanges(&messages, 1);

        assert_eq!(select(&exchanges, None, 64 * 1024), Some(1));
    }

    #[test]
    fn reports_no_progress_when_one_exchange_exceeds_the_request() {
        let huge = "x".repeat(10_000);
        let messages = [
            message(Role::User, &huge),
            message(Role::Assistant, "reply"),
        ];
        let exchanges = exchanges(&messages, 1);

        assert_eq!(select(&exchanges, None, 8 * 1024), None);
    }

    #[test]
    fn prepares_only_when_over_budget_and_summarizing_helps() {
        let text = "x".repeat(1_000);
        let messages: Vec<Message> = (0..10)
            .map(|index| {
                message(
                    if index % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    &text,
                )
            })
            .collect();
        let exchanges = exchanges(&messages, 4);
        let budget = 8 * 1024;

        assert_eq!(
            prepare(&exchanges, None, 0, budget, 0, budget),
            None,
            "a fitting request is left alone"
        );
        assert_eq!(
            prepare(&exchanges, None, 0, budget + 7_000, 0, budget),
            None,
            "summarizing cannot absorb an oversized pending input"
        );

        let prepared = prepare(&exchanges, None, 0, budget + 1, 0, budget).expect("summary helps");

        assert_eq!(prepared.through_run, exchanges[2].run_id);
        assert_eq!(prepared.message_ids.len(), 6);
        assert!(prepared.source_bytes <= budget);
    }

    #[test]
    fn request_quotes_the_transcript_and_prior_summary() {
        let mut interrupted = message(Role::Assistant, "partial");
        interrupted.status = MessageStatus::Interrupted;
        let messages = [message(Role::User, "question"), interrupted];
        let exchanges = exchanges(&messages, 1);

        let request = request(&exchanges, Some("earlier facts"));

        assert_eq!(request.len(), 2);
        assert_eq!(request[0].role, Role::System);
        assert_eq!(request[1].role, Role::User);
        assert!(request[1].content.contains("earlier facts"));
        assert!(request[1].content.contains("User:\nquestion"));
        assert!(
            request[1]
                .content
                .contains("interrupted before it finished")
        );
    }

    #[test]
    fn bounded_summary_cuts_on_a_character_boundary() {
        let summary = "é".repeat(5_000);

        let bounded = bounded_summary(summary, 8 * 1024);

        assert!(bounded.len() <= 1024);
        assert!(bounded.ends_with("[Summary truncated at its size limit.]"));
    }
}
