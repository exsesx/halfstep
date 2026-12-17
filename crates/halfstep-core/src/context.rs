//! Builds requests from retained history, and measures them for the usage readout.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::compaction::{self, Exchange};
use crate::store::Store;
use crate::{
    BYTES_PER_TOKEN, ChatError, ContextManifest, ContextMessage, ContextUsage,
    DEFAULT_CONTEXT_TOKENS, ImageAttachment, MAX_CONTEXT_IMAGE_BYTES, Message, MessageId, Role,
    RunId, RunStatus, SessionSnapshot, WorkingStateKind, context_budget_bytes,
};

/// Pixels per estimated image token, as Anthropic documents for its image inputs.
const PIXELS_PER_IMAGE_TOKEN: u64 = 750;
/// Fewest tokens estimated for one image; OpenAI charges at least this for low detail.
const MIN_IMAGE_TOKENS: u64 = 85;
/// Most tokens estimated for one image: Claude's cost for the largest image it reads
/// without downscaling, 2576 × 2576 pixels in 28-pixel patches. Larger images are
/// downscaled first.
const MAX_IMAGE_TOKENS: u64 = 92 * 92;
/// Estimated tokens for one PDF page: providers send its text, which Anthropic puts
/// at 1,500 to 3,000 tokens a page, and an image of the page as well.
const PDF_PAGE_TOKENS: u64 = 3_000;

/// Continuation instruction after a retried attempt's retained partial reply.
const RESUMED_NOTE: &str = "The prior attempt at the pending user request was interrupted or failed. Any retained partial text is included above. Continue the pending request without treating partial output as a completed answer.";

/// Frames the user's standing instructions, the first message of every reply.
const INSTRUCTIONS_PREAMBLE: &str =
    "The user's standing instructions, which apply to every conversation:\n\n";

/// Frames the conversation's chat context, sent right after the instructions.
const CHAT_CONTEXT_PREAMBLE: &str =
    "What the user said this conversation is for. Keep it in mind in every reply:\n\n";

/// Text for one planned message, kept borrowed until [`Plan::materialize`] needs an
/// owned string so measuring context usage never copies instructions, summaries, or
/// unfinished replies.
enum DraftContent<'a> {
    Borrowed(&'a str),
    Prefixed(&'static str, &'a str),
    WithNote(&'a str, &'static str),
    Owned(String),
}

impl DraftContent<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Borrowed(text) => text.len(),
            Self::Prefixed(prefix, text) => prefix.len() + text.len(),
            Self::WithNote(text, note) => text.len() + 2 + note.len(),
            Self::Owned(text) => text.len(),
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::Borrowed(text) => text.to_owned(),
            Self::Prefixed(prefix, text) => {
                let mut out = String::with_capacity(prefix.len() + text.len());
                out.push_str(prefix);
                out.push_str(text);

                out
            }
            Self::WithNote(text, note) => {
                let mut out = String::with_capacity(text.len() + 2 + note.len());
                out.push_str(text);
                out.push_str("\n\n");
                out.push_str(note);

                out
            }
            Self::Owned(text) => text,
        }
    }

    #[cfg(test)]
    fn render(&self) -> String {
        match self {
            Self::Borrowed(text) => (*text).to_owned(),
            Self::Prefixed(prefix, text) => format!("{prefix}{text}"),
            Self::WithNote(text, note) => format!("{text}\n\n{note}"),
            Self::Owned(text) => text.clone(),
        }
    }
}

/// One request message before its image bytes are loaded. History text is borrowed,
/// so measuring a request copies none of it.
struct Draft<'a> {
    role: Role,
    content: DraftContent<'a>,
    /// The history message this draft sends, which owns any images.
    source: Option<&'a Message>,
}

/// The exact request a run would send, without image bytes.
pub(crate) struct Plan<'a> {
    drafts: Vec<Draft<'a>>,
    working_state_sources: Vec<MessageId>,
    resumed_partial: bool,
    /// The summary sent in place of earlier exchanges, with its framed size.
    summary: Option<(&'a str, usize)>,
    summarized_through: Option<RunId>,
    /// Verbatim exchanges after the latest summary, oldest first.
    exchanges: Vec<Exchange<'a>>,
    instructions_bytes: usize,
    chat_context_bytes: usize,
}

/// Plans the request answering `batch`: the standing `instructions`, the chat
/// context, pins, the latest summary, every executed exchange after it, and the
/// batch's inputs.
///
/// The leading system messages are ordered from least to most often changed, so an
/// edit to a later one keeps the provider's cached prefix up to it.
pub(crate) fn plan<'a>(
    session: &'a SessionSnapshot,
    batch: &[MessageId],
    instructions: &'a str,
) -> Plan<'a> {
    let mut drafts = Vec::with_capacity(session.messages.len().saturating_add(5));
    let mut framed = |preamble: &'static str, text: &'a str| {
        let text = text.trim();

        if text.is_empty() {
            return 0;
        }

        drafts.push(Draft {
            role: Role::System,
            content: DraftContent::Prefixed(preamble, text),
            source: None,
        });

        text.len()
    };
    let instructions_bytes = framed(INSTRUCTIONS_PREAMBLE, instructions);
    let chat_context_bytes = framed(
        CHAT_CONTEXT_PREAMBLE,
        session.chat_context.as_deref().unwrap_or_default(),
    );
    let mut working_state_sources = Vec::new();
    // Retired Correction records stay stored but are not sent; their text is ordinary history.
    let mut pinned_texts = HashSet::new();
    // Pins with the same text, such as one message pinned twice by an older build,
    // are sent once.
    let pins = session
        .working_state
        .iter()
        .filter(|record| record.kind == WorkingStateKind::Pin)
        .filter(|record| pinned_texts.insert(record.content.as_str()))
        .collect::<Vec<_>>();

    if !pins.is_empty() {
        const HEADER: &str = "Explicit user-maintained working state, with source message IDs:\n";
        let capacity = HEADER.len()
            + pins
                .iter()
                .map(|record| record.content.len() + 48)
                .sum::<usize>();
        let mut instructions = String::with_capacity(capacity);
        instructions.push_str(HEADER);

        for record in pins {
            let _ = writeln!(
                instructions,
                "{:?} [{}]: {}",
                record.kind, record.source_message_id, record.content
            );
            working_state_sources.push(record.source_message_id);
        }

        drafts.push(Draft {
            role: Role::System,
            content: DraftContent::Owned(instructions),
            source: None,
        });
    }

    // A summary whose run is missing cannot mark a boundary, so it is not sent.
    let compaction = session.compactions.last().and_then(|compaction| {
        session
            .runs
            .iter()
            .position(|run| run.id == compaction.through_run)
            .map(|index| (compaction, index + 1))
    });
    let mut included_inputs = HashSet::new();
    let mut summary = None;
    let first_verbatim = compaction.map_or(0, |(compaction, first)| {
        let content = DraftContent::Prefixed(compaction::SUMMARY_PREAMBLE, &compaction.summary);
        summary = Some((compaction.summary.as_str(), content.len()));
        drafts.push(Draft {
            role: Role::System,
            content,
            source: None,
        });

        for run in &session.runs[..first] {
            included_inputs.extend(run.inputs().iter().copied());
        }

        first
    });

    let messages: HashMap<MessageId, &Message> = session
        .messages
        .iter()
        .map(|message| (message.id, message))
        .collect();
    let sendable = |id: MessageId| {
        messages
            .get(&id)
            .copied()
            .filter(|message| !message.content.trim().is_empty() || !message.images.is_empty())
    };
    // Only an attempt that left text is continued; an empty one is simply retried.
    // The attempt being continued gets the trailing continuation note instead.
    let resumed_run = session
        .runs
        .iter()
        .rfind(|run| {
            run.inputs() == batch
                && run.status != RunStatus::Complete
                && sendable(run.assistant_id).is_some()
        })
        .map(|run| run.id);
    let resumed_partial = resumed_run.is_some();
    let pending = session
        .pending
        .iter()
        .map(|pending| pending.message_id)
        .collect::<HashSet<_>>();
    let mut exchanges = Vec::with_capacity(session.runs.len().saturating_sub(first_verbatim));

    for run in &session.runs[first_verbatim..] {
        let mut exchange = Exchange {
            run_id: run.id,
            messages: Vec::new(),
            compactable: run.status != RunStatus::Running
                && !run.inputs().iter().any(|input| pending.contains(input)),
            request_bytes: 0,
            image_bytes: 0,
        };
        let mut send = |message: &'a Message, note: Option<&'static str>| {
            let content = match note {
                Some(note) => DraftContent::WithNote(message.content.as_str(), note),
                None => DraftContent::Borrowed(message.content.as_str()),
            };
            exchange.messages.push(message);
            exchange.request_bytes += content.len() + image_load(message);
            exchange.image_bytes += image_bytes(message);
            drafts.push(Draft {
                role: message.role,
                content,
                source: Some(message),
            });
        };

        for &input in run.inputs() {
            if included_inputs.insert(input)
                && let Some(message) = sendable(input)
            {
                send(message, None);
            }
        }

        let note = if resumed_run == Some(run.id) {
            None
        } else {
            unfinished_note(run.status)
        };

        if let Some(message) = sendable(run.assistant_id) {
            send(message, note);
        }

        exchanges.push(exchange);
    }

    for &input in batch {
        if included_inputs.insert(input)
            && let Some(message) = sendable(input)
        {
            drafts.push(Draft {
                role: message.role,
                content: DraftContent::Borrowed(message.content.as_str()),
                source: Some(message),
            });
        }
    }

    if resumed_partial {
        drafts.push(Draft {
            role: Role::System,
            content: DraftContent::Borrowed(RESUMED_NOTE),
            source: None,
        });
    }

    Plan {
        drafts,
        working_state_sources,
        resumed_partial,
        summary,
        summarized_through: compaction.map(|(compaction, _)| compaction.through_run),
        exchanges,
        instructions_bytes,
        chat_context_bytes,
    }
}

impl<'session> Plan<'session> {
    pub(crate) fn text_bytes(&self) -> usize {
        self.drafts.iter().map(|draft| draft.content.len()).sum()
    }

    pub(crate) fn image_bytes(&self) -> usize {
        self.sources().map(image_bytes).sum()
    }

    /// Text bytes plus each image's estimated tokens in byte terms, the measure the
    /// context budget limits.
    pub(crate) fn load(&self) -> usize {
        self.text_bytes() + self.sources().map(image_load).sum::<usize>()
    }

    pub(crate) fn usage(&self, window_tokens: usize, budget: usize) -> ContextUsage {
        ContextUsage {
            estimated_tokens: self.load().div_ceil(BYTES_PER_TOKEN),
            window_tokens,
            compact_at_tokens: budget / BYTES_PER_TOKEN,
            image_bytes: self.image_bytes(),
            image_budget_bytes: MAX_CONTEXT_IMAGE_BYTES,
            summarized: self.summarized_through.is_some(),
        }
    }

    /// A summarizing request when this one is over budget and summarizing can fix that.
    pub(crate) fn compaction(&self, budget: usize) -> Option<compaction::Prepared> {
        let (prior, prior_bytes) = self.summary.unzip();

        compaction::prepare(
            &self.exchanges,
            prior,
            prior_bytes.unwrap_or(0),
            self.load(),
            self.image_bytes(),
            budget,
        )
    }

    /// Loads image bytes and enforces both budgets.
    ///
    /// # Errors
    /// Returns context-limit, image-limit, or storage errors.
    pub(crate) fn materialize(
        self,
        store: &Store,
        session: &SessionSnapshot,
        budget: usize,
    ) -> Result<(Vec<ContextMessage>, ContextManifest), ChatError> {
        let image_count = self.sources().map(|message| message.images.len()).sum();
        let image_bytes = self.image_bytes();

        if image_bytes > MAX_CONTEXT_IMAGE_BYTES {
            return Err(ChatError::ImageContextLimit {
                bytes: image_bytes,
                budget: MAX_CONTEXT_IMAGE_BYTES,
            });
        }

        let message_count = self.sources().count();
        let utf8_bytes = self.text_bytes();
        let load = self.load();

        if load > budget {
            return Err(ChatError::ContextLimit {
                bytes: load,
                budget,
            });
        }

        let mut messages = Vec::with_capacity(self.drafts.len());

        for draft in self.drafts {
            let images = draft
                .source
                .map_or(&[][..], |message| &message.images)
                .iter()
                .map(|image| store.image(session.id, image.id))
                .collect::<Result<Vec<_>, _>>()?;
            messages.push(ContextMessage {
                role: draft.role,
                content: draft.content.into_string(),
                images,
            });
        }

        Ok((
            messages,
            ContextManifest {
                message_count,
                working_state_sources: self.working_state_sources,
                utf8_bytes,
                budget_bytes: budget,
                resumed_partial: self.resumed_partial,
                image_count,
                image_bytes,
                image_budget_bytes: MAX_CONTEXT_IMAGE_BYTES,
                summarized_through: self.summarized_through,
                instructions_bytes: self.instructions_bytes,
                chat_context_bytes: self.chat_context_bytes,
            },
        ))
    }

    fn sources(&self) -> impl Iterator<Item = &'session Message> + '_ {
        self.drafts.iter().filter_map(|draft| draft.source)
    }
}

impl SessionSnapshot {
    /// Estimates the next request against a model accepting `window_tokens` input
    /// tokens, or [`DEFAULT_CONTEXT_TOKENS`] when the limit is unknown, summarizing at
    /// `compact_at_percent` full, with the standing `instructions` the engine sends.
    ///
    /// With work pending this is the request that answers it; otherwise it is the
    /// retained context a new message would be added to.
    #[must_use]
    pub fn context_usage(
        &self,
        window_tokens: Option<usize>,
        compact_at_percent: u8,
        instructions: &str,
    ) -> ContextUsage {
        let window = window_tokens.unwrap_or(DEFAULT_CONTEXT_TOKENS);
        let budget = context_budget_bytes(window, compact_at_percent);

        plan(self, &next_batch(self), instructions).usage(window, budget)
    }
}

/// The pending inputs a plain start answers: a batch steering joined, or an
/// unfinished batch retried whole, so Resume after Stop or a failure answers the
/// same inputs; otherwise one input.
pub(crate) fn next_batch(session: &SessionSnapshot) -> Vec<MessageId> {
    let pending = session
        .pending
        .iter()
        .map(|pending| pending.message_id)
        .collect::<Vec<_>>();

    if let Some(end) = session
        .steered_through
        .and_then(|target| pending.iter().position(|id| *id == target))
    {
        return pending[..=end].to_vec();
    }

    if let Some(run) = session
        .runs
        .last()
        .filter(|run| run.status != RunStatus::Complete)
        && pending.starts_with(run.inputs())
    {
        return run.inputs().to_vec();
    }

    pending.into_iter().take(1).collect()
}

/// Request-only text after an unfinished reply that later messages follow.
///
/// It is appended to the reply rather than sent as a system message because some
/// providers hoist every system message to the top, which would lose its position.
fn unfinished_note(status: RunStatus) -> Option<&'static str> {
    match status {
        RunStatus::Stopped => Some(
            "[Halfstep note: the user stopped this reply before it finished, so it is incomplete. The messages that follow continue the conversation and may redirect it.]",
        ),
        RunStatus::Interrupted | RunStatus::Failed => Some(
            "[Halfstep note: this reply was cut off before it finished, so it is incomplete. The messages that follow continue the conversation.]",
        ),
        RunStatus::Running | RunStatus::Complete => None,
    }
}

/// Encoded attachment bytes the `inputs` themselves carry, apart from history.
pub(crate) fn attachment_bytes(session: &SessionSnapshot, inputs: &[MessageId]) -> usize {
    session
        .messages
        .iter()
        .filter(|message| inputs.contains(&message.id))
        .map(image_bytes)
        .fold(0usize, usize::saturating_add)
}

/// The budget load the `inputs` themselves carry, text and attachments, apart from
/// history.
pub(crate) fn input_load(session: &SessionSnapshot, inputs: &[MessageId]) -> usize {
    session
        .messages
        .iter()
        .filter(|message| inputs.contains(&message.id))
        .map(|message| message.content.len().saturating_add(image_load(message)))
        .fold(0usize, usize::saturating_add)
}

fn image_bytes(message: &Message) -> usize {
    message
        .images
        .iter()
        .fold(0usize, |total, image| total.saturating_add(image.byte_len))
}

/// An image's estimated input tokens, in the byte units the text budget uses.
fn image_load(message: &Message) -> usize {
    message
        .images
        .iter()
        .map(image_tokens)
        .fold(0usize, |total, tokens| {
            total.saturating_add(tokens.saturating_mul(BYTES_PER_TOKEN))
        })
}

/// Estimated input tokens for one image, from its pixel count, or for a PDF, from
/// its pages.
fn image_tokens(image: &ImageAttachment) -> usize {
    if image.is_pdf() {
        let pages = u64::from(image.pages.unwrap_or(1).max(1));

        return usize::try_from(pages * PDF_PAGE_TOKENS).unwrap_or(usize::MAX);
    }

    let pixels = u64::from(image.width) * u64::from(image.height);
    let tokens = (pixels / PIXELS_PER_IMAGE_TOKEN).clamp(MIN_IMAGE_TOKENS, MAX_IMAGE_TOKENS);

    usize::try_from(tokens).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImageId, MessageStatus, WorkingState};

    #[test]
    fn identical_pins_are_sent_once() {
        let mut session = SessionSnapshot::new("Pins".to_owned(), 0);
        for _ in 0..2 {
            session.working_state.push(WorkingState {
                kind: WorkingStateKind::Pin,
                source_message_id: MessageId::new(),
                content: "Halfstep is ready".to_owned(),
            });
        }

        let plan = plan(&session, &[], "");

        assert_eq!(plan.working_state_sources.len(), 1);
        assert_eq!(
            plan.drafts[0]
                .content
                .render()
                .matches("Halfstep is ready")
                .count(),
            1
        );
    }

    #[test]
    fn instructions_and_chat_context_lead_in_order_and_count_toward_the_budget() {
        let mut session = SessionSnapshot::new("Layers".to_owned(), 0);
        session.working_state.push(WorkingState {
            kind: WorkingStateKind::Pin,
            source_message_id: MessageId::new(),
            content: "Pinned fact".to_owned(),
        });
        let bare = plan(&session, &[], " \n ");
        let (bare_load, bare_drafts, bare_bytes) =
            (bare.load(), bare.drafts.len(), bare.instructions_bytes);
        session.chat_context = Some("Postgres 17 migration".to_owned());

        let layered = plan(&session, &[], "Never use em dashes.\n");

        let contents = layered
            .drafts
            .iter()
            .map(|draft| draft.content.render())
            .collect::<Vec<_>>();
        assert_eq!(
            contents[0],
            format!("{INSTRUCTIONS_PREAMBLE}Never use em dashes.")
        );
        assert_eq!(
            contents[1],
            format!("{CHAT_CONTEXT_PREAMBLE}Postgres 17 migration")
        );
        assert!(contents[2].contains("Pinned fact"));
        assert!(
            layered.drafts[..3]
                .iter()
                .all(|draft| draft.role == Role::System)
        );
        assert_eq!(layered.instructions_bytes, "Never use em dashes.".len());
        assert_eq!(layered.chat_context_bytes, "Postgres 17 migration".len());
        assert_eq!(
            layered.load(),
            bare_load + contents[0].len() + contents[1].len()
        );

        assert_eq!(bare_drafts, 1, "blank instructions send nothing");
        assert_eq!(bare_bytes, 0);
    }

    #[test]
    fn images_count_by_estimated_tokens_within_provider_bounds() {
        let image = |width, height| ImageAttachment {
            id: ImageId::new(),
            mime_type: "image/png".to_owned(),
            width,
            height,
            byte_len: 1,
            name: None,
            pages: None,
        };
        let message = Message {
            id: MessageId::new(),
            role: Role::User,
            content: String::new(),
            status: MessageStatus::Complete,
            created_at_ms: 0,
            run_id: None,
            images: vec![image(1, 1), image(750, 1_000), image(8_000, 8_000)],
        };

        assert_eq!(image_tokens(&message.images[0]), 85);
        assert_eq!(image_tokens(&message.images[1]), 1_000);
        assert_eq!(image_tokens(&message.images[2]), 8_464);
        assert_eq!(image_load(&message), (85 + 1_000 + 8_464) * BYTES_PER_TOKEN);
    }

    #[test]
    fn a_pdf_counts_by_its_pages() {
        let pdf = ImageAttachment {
            id: ImageId::new(),
            mime_type: crate::PDF_MIME_TYPE.to_owned(),
            width: 0,
            height: 0,
            byte_len: 1,
            name: None,
            pages: Some(12),
        };

        assert_eq!(image_tokens(&pdf), 12 * 3_000);
    }
}
