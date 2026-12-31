use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    CredentialId, Failure, JsonFailure, ModelSelection, ReasoningEffort, Role, StorageFailure,
    WebAccess, WebActivity, WebSource,
};

macro_rules! id_type {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub(crate) fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

id_type!(
    SessionId,
    "A stable conversation identity preserved across launches."
);
id_type!(
    MessageId,
    "A stable identity for one accepted user or assistant message."
);
id_type!(
    ImageId,
    "A stable identity for one encoded image retained with a conversation."
);
id_type!(
    RunId,
    "A generation identity that rejects output from canceled runs."
);

impl SessionId {
    pub(crate) fn parse(text: &str) -> Result<Self, uuid::Error> {
        Uuid::parse_str(text).map(Self)
    }
}

/// How a new input participates in the current conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredInputMode")]
pub enum InputMode {
    /// Wait for earlier requests, then get an answer of its own. After a stop or a
    /// failure it joins the unfinished turn instead, as a steer does.
    Queue,
    /// Stop the active reply and answer this input together with the turn it
    /// interrupts; anything else queued keeps waiting for the turns after.
    Steer,
}

/// Every mode name ever journaled, so older exports keep their meaning.
#[derive(Deserialize)]
enum StoredInputMode {
    Queue,
    Steer,
    #[serde(rename = "FollowUp")]
    LegacyFollowUp,
    #[serde(rename = "Correction")]
    LegacyCorrection,
}

impl From<StoredInputMode> for InputMode {
    fn from(mode: StoredInputMode) -> Self {
        match mode {
            StoredInputMode::Queue | StoredInputMode::LegacyFollowUp => Self::Queue,
            StoredInputMode::Steer | StoredInputMode::LegacyCorrection => Self::Steer,
        }
    }
}

/// Whether an assistant message reached a successful provider terminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageStatus {
    Complete,
    Streaming,
    Interrupted,
    Failed,
}

/// Application-owned chat text, including partial and failed assistant output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub role: Role,
    pub content: String,
    pub status: MessageStatus,
    pub created_at_ms: u64,
    pub run_id: Option<RunId>,
    /// Image references only; encoded bytes live in separate storage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::ImageAttachment>,
}

/// A durable request waiting for its successful answer or explicit replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInput {
    pub message_id: MessageId,
    pub selection: ModelSelection,
}

/// The terminal distinction between success, interruption, stop, and failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Running,
    Complete,
    Stopped,
    Interrupted,
    Failed,
}

/// The exact sources and budget used to build a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextManifest {
    /// History messages sent, the batch's own inputs included. Builds before schema
    /// version 7 listed their IDs instead; migration keeps only the count.
    #[serde(default)]
    pub message_count: usize,
    pub working_state_sources: Vec<MessageId>,
    pub utf8_bytes: usize,
    pub budget_bytes: usize,
    pub resumed_partial: bool,
    /// Number of original encoded images included in this request.
    #[serde(default)]
    pub image_count: usize,
    /// Encoded image bytes, counted separately from UTF-8 text.
    #[serde(default)]
    pub image_bytes: usize,
    /// Maximum encoded image bytes permitted for this request.
    #[serde(default)]
    pub image_budget_bytes: usize,
    /// The last run covered by the summary sent in place of earlier exchanges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized_through: Option<RunId>,
    /// UTF-8 bytes of the standing instructions sent, 0 when none were.
    #[serde(default)]
    pub instructions_bytes: usize,
    /// UTF-8 bytes of the conversation's chat context sent, 0 when none was.
    #[serde(default)]
    pub chat_context_bytes: usize,
}

/// A provider attempt and its associated assistant message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    /// The last user input this attempt answers; see [`Run::inputs`] for the whole batch.
    pub input_id: MessageId,
    /// Every user input this attempt answers, in message order. Empty in snapshots
    /// written before steering batched inputs, where `input_id` is the only one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_ids: Vec<MessageId>,
    pub assistant_id: MessageId,
    pub selection: ModelSelection,
    /// The credential revision bound when the run started, absent after a reload.
    #[serde(skip)]
    pub credential_id: Option<CredentialId>,
    pub status: RunStatus,
    /// Presentable failure text, kept for display compatibility.
    pub error: Option<String>,
    /// The sanitized category and diagnostic behind `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    pub context: ContextManifest,
    /// Pages the reply cited, in first-cited order without repeats.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<WebSource>,
    /// The provider web step under way while the reply streams; never stored.
    #[serde(skip)]
    pub web_activity: Option<WebActivity>,
}

impl Run {
    /// The user inputs this attempt answers, in message order.
    #[must_use]
    pub fn inputs(&self) -> &[MessageId] {
        if self.input_ids.is_empty() {
            std::slice::from_ref(&self.input_id)
        } else {
            &self.input_ids
        }
    }
}

/// Explicit user-maintained context, without inferred facts or opaque summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkingStateKind {
    Pin,
    /// Written by the retired Correction mode. Still loads, but is no longer sent;
    /// the instruction remains in history as an ordinary user message.
    Correction,
}

/// A protected instruction with its original message as provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingState {
    pub kind: WorkingStateKind,
    pub source_message_id: MessageId,
    pub content: String,
}

/// The authoritative state of one isolated conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: SessionId,
    pub title: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub paused: bool,
    pub last_error: Option<String>,
    /// The sanitized category and diagnostic behind `last_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<Failure>,
    pub messages: Vec<Message>,
    pub pending: Vec<PendingInput>,
    pub runs: Vec<Run>,
    pub working_state: Vec<WorkingState>,
    /// What the user said this conversation is for, sent before every reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_context: Option<String>,
    /// Summaries written when the context filled, oldest first. Only the last is sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compactions: Vec<Compaction>,
    /// Whether a summary of earlier exchanges is being written before the next reply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compacting: bool,
    /// Whether the user named this conversation; an automatic title never replaces
    /// it, and only regenerating does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_edited: bool,
    /// The last of the pending inputs that steering joined into one reply before
    /// any run started answering them, as when it steers during a summary. Stored,
    /// so Stop, a failed summary, or a restart cannot split the batch; cleared once
    /// a run takes the batch over in [`Run::inputs`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steered_through: Option<MessageId>,
}

impl SessionSnapshot {
    pub(crate) fn new(title: String, now: u64) -> Self {
        Self {
            id: SessionId::new(),
            title,
            created_at_ms: now,
            updated_at_ms: now,
            paused: false,
            last_error: None,
            last_failure: None,
            messages: Vec::new(),
            pending: Vec::new(),
            runs: Vec::new(),
            working_state: Vec::new(),
            chat_context: None,
            compactions: Vec::new(),
            compacting: false,
            title_edited: false,
            steered_through: None,
        }
    }

    /// Whether a run has started answering `message`. A started input that is still
    /// pending belongs to Stop and Resume rather than to the queue.
    #[must_use]
    pub fn is_started(&self, message: MessageId) -> bool {
        self.runs.iter().any(|run| run.inputs().contains(&message))
    }

    /// Whether `message` still waits for a successful answer, started or not.
    #[must_use]
    pub fn is_pending(&self, message: MessageId) -> bool {
        self.pending
            .iter()
            .any(|pending| pending.message_id == message)
    }

    /// Whether `message` waits for its turn: pending, and no run has started
    /// answering it. Only queued inputs can be edited, held, or withdrawn.
    #[must_use]
    pub fn is_queued(&self, message: MessageId) -> bool {
        self.is_pending(message) && !self.is_started(message)
    }

    /// Appends text streamed into the reply `run` is writing, when that reply is `from`
    /// bytes long, as [`EngineEvent::ReplyStreamed`] reports it. Text after a web step
    /// also ends the step. Returns whether the text applied.
    pub fn append_streamed(&mut self, run: RunId, from: usize, text: &str) -> bool {
        let Some(message) = self
            .messages
            .iter_mut()
            .rfind(|message| message.run_id == Some(run) && message.role == Role::Assistant)
            .filter(|message| message.content.len() == from)
        else {
            return false;
        };
        message.content.push_str(text);

        if let Some(run) = self.runs.iter_mut().rfind(|record| record.id == run) {
            run.web_activity = None;
        }

        true
    }

    /// Whether a reply or a summary of earlier exchanges is being written.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.compacting || self.runs.iter().any(|run| run.status == RunStatus::Running)
    }
}

/// A model-written summary that stands in for earlier exchanges in future requests.
///
/// The covered messages stay in history and exports. Each summary folds in the one
/// before it, so a request carries only the latest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    /// The last run whose exchange this summary covers; later runs are sent verbatim.
    pub through_run: RunId,
    /// Messages newly folded into this summary, in history order.
    pub message_ids: Vec<MessageId>,
    pub summary: String,
    /// The connection and model that wrote the summary.
    pub selection: ModelSelection,
    pub created_at_ms: u64,
    /// UTF-8 bytes of the transcript and earlier summary this one replaced.
    pub source_bytes: usize,
}

/// UTF-8 bytes counted as one token when estimating a request.
///
/// English averages about four bytes per token and CJK text about three, so this
/// errs toward summarizing early rather than overflowing a model's real limit.
pub const BYTES_PER_TOKEN: usize = 3;

/// Input tokens assumed for a model whose limit the connection does not know.
pub const DEFAULT_CONTEXT_TOKENS: usize = 128_000;

/// Percent of a model's input limit a request may fill before earlier exchanges are
/// summarized, leaving room for the reply and for estimation error.
pub const DEFAULT_COMPACT_AT_PERCENT: u8 = 90;

/// The lowest summarizing threshold accepted; lower ones summarize almost every turn.
pub const MIN_COMPACT_AT_PERCENT: u8 = 50;

/// The highest summarizing threshold accepted, keeping room for the reply.
pub const MAX_COMPACT_AT_PERCENT: u8 = 95;

/// Most UTF-8 bytes accepted for the standing instructions or for one conversation's
/// chat context, about 2,700 estimated tokens each. Summarizing cannot shrink either.
pub const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// How full the next request's context is, measured like the request itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextUsage {
    /// Estimated input tokens of instructions, working state, summary, history, and images.
    pub estimated_tokens: usize,
    /// The model's input limit in tokens, or [`DEFAULT_CONTEXT_TOKENS`] when unknown.
    pub window_tokens: usize,
    /// The estimate at which earlier exchanges are summarized before the next reply.
    pub compact_at_tokens: usize,
    /// Encoded image bytes replayed from history, limited separately.
    pub image_bytes: usize,
    pub image_budget_bytes: usize,
    /// Whether earlier exchanges are represented by a summary.
    pub summarized: bool,
}

/// Conversation picker data, without loading transcript text into the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    pub updated_at_ms: u64,
    pub paused: bool,
    pub pending_count: usize,
    /// Messages in the transcript, queued inputs included. With no chat context,
    /// zero means the conversation was never written in, whatever its title says.
    #[serde(default)]
    pub message_count: usize,
    /// Whether the conversation has chat context, which also makes it written in.
    #[serde(default)]
    pub has_chat_context: bool,
}

/// Evidence that an input transaction committed before inference could start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedInput {
    pub session_id: SessionId,
    pub message_id: MessageId,
}

/// Request bounds and options: the context budget, when to summarize, the longest
/// reply kept, and the provider web tools replies may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// A cap on each request's context in UTF-8 bytes, with images counted by their
    /// estimated tokens. `None` follows each model's input limit, as reported by
    /// [`Backend::context_window`](crate::Backend::context_window).
    pub context_budget_bytes: Option<usize>,
    /// Percent of the model's input limit a request may fill before summarizing,
    /// clamped to [`MIN_COMPACT_AT_PERCENT`]..=[`MAX_COMPACT_AT_PERCENT`].
    pub compact_at_percent: u8,
    /// Maximum UTF-8 bytes accepted from one assistant generation.
    pub response_limit_bytes: usize,
    /// Provider web tools attached to replies.
    pub web: WebAccess,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            context_budget_bytes: None,
            compact_at_percent: DEFAULT_COMPACT_AT_PERCENT,
            response_limit_bytes: 1024 * 1024,
            web: WebAccess::Off,
        }
    }
}

/// The app's settings a running engine applies from the next request; one already
/// running keeps what it started with. The engine does not save them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSettings {
    /// Percent of the model's input limit a request may fill before summarizing.
    pub compact_at_percent: u8,
    /// Provider web tools attached to replies.
    pub web: WebAccess,
    /// Standing instructions sent first in every reply, in every conversation.
    /// Empty text sends none.
    pub instructions: String,
    /// Models whose replies run fast, matched by provider, model, and account.
    pub fast_models: Vec<ModelSelection>,
    /// The thinking effort replies use, per model, matched like `fast_models`. A
    /// model without an entry keeps the provider's default.
    pub reasoning_efforts: Vec<ModelEffort>,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            compact_at_percent: DEFAULT_COMPACT_AT_PERCENT,
            web: WebAccess::Off,
            instructions: String::new(),
            fast_models: Vec::new(),
            reasoning_efforts: Vec::new(),
        }
    }
}

/// The thinking effort the user chose for one model and account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEffort {
    pub model: ModelSelection,
    pub effort: ReasoningEffort,
}

/// The context bytes a request may use before summarizing, for a model accepting
/// `window_tokens` input tokens and summarizing at `compact_at_percent` full.
///
/// The percent is clamped to [`MIN_COMPACT_AT_PERCENT`]..=[`MAX_COMPACT_AT_PERCENT`].
#[must_use]
pub fn context_budget_bytes(window_tokens: usize, compact_at_percent: u8) -> usize {
    let percent = compact_at_percent.clamp(MIN_COMPACT_AT_PERCENT, MAX_COMPACT_AT_PERCENT);

    window_tokens
        .saturating_mul(usize::from(percent))
        .saturating_mul(BYTES_PER_TOKEN)
        / 100
}

/// A coalesced UI notification; queries remain the authoritative refresh path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "snapshot events dominate and are moved through a short coalescing queue; boxing would change the public API"
)]
pub enum EngineEvent {
    SessionChanged(SessionSnapshot),
    /// The latest reply transition across all conversations, independent of snapshot
    /// refreshes. Running includes summarization and dispatch between queued turns;
    /// a failed start has no run but still reports failure. A held queue or deletion
    /// of the conversation with an unread transition reports `Stopped`.
    ReplyStatus {
        session: SessionId,
        status: RunStatus,
    },
    /// Text a running reply streamed since the conversation's previous event. Apply it
    /// to the latest snapshot with [`SessionSnapshot::append_streamed`]; when that
    /// fails, an event was missed and the conversation should be loaded again.
    ReplyStreamed {
        session: SessionId,
        run: RunId,
        /// The reply's length in bytes before `text`.
        from: usize,
        text: String,
    },
    SessionDeleted(SessionId),
    StorageFailed(ChatError),
}

/// Errors the caller can present without examining provider-specific types.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChatError {
    #[error("chat worker is closed")]
    Closed,
    #[error("conversation {0} was not found")]
    NotFound(SessionId),
    #[error("enter a message or attach an image before sending")]
    EmptyInput,
    #[error("attach at most {maximum} images to one message")]
    TooManyImages { maximum: usize },
    #[error("each image must contain at most {maximum} encoded bytes")]
    ImageTooLarge { maximum: usize },
    #[error("image could not be accepted: {0}")]
    InvalidImage(&'static str),
    #[error("each PDF must contain at most {maximum} bytes")]
    PdfTooLarge { maximum: usize },
    #[error("each PDF must have at most {maximum} pages")]
    TooManyPdfPages { maximum: u32 },
    #[error("PDF could not be accepted: {0}")]
    InvalidPdf(&'static str),
    #[error("image {0} was not found in this conversation")]
    ImageNotFound(ImageId),
    #[error(
        "conversation images exceed the encoded-image context limit ({bytes}/{budget} bytes); start a new conversation, existing images remain saved"
    )]
    ImageContextLimit { bytes: usize, budget: usize },
    /// Attachments sent together that one request could never carry, whatever
    /// earlier history is summarized.
    #[error(
        "attachments sent together total {bytes} bytes, over the {maximum}-byte limit for one request; send fewer or smaller files at a time"
    )]
    AttachmentsTooLarge { bytes: usize, maximum: usize },
    /// Inputs answered together that alone exceed the model's context budget, so
    /// neither summarizing history nor a new conversation can make them fit.
    #[error(
        "message is too large for the model's context limit (about {} of {} tokens); shorten it or choose a model with a larger context window",
        .bytes / BYTES_PER_TOKEN,
        .budget / BYTES_PER_TOKEN
    )]
    InputTooLarge { bytes: usize, budget: usize },
    #[error("choose a model in Providers before sending")]
    EmptyModel,
    #[error("message is not part of this conversation")]
    InvalidSource,
    #[error("instructions must be at most {maximum} bytes")]
    InstructionsTooLong { maximum: usize },
    #[error("message is no longer waiting in the queue")]
    NotQueued,
    #[error("message was already sent")]
    AlreadySent,
    #[error("enter a title")]
    EmptyTitle,
    #[error("conversation storage schema {found} is newer than this application supports")]
    UnsupportedSchema { found: i64 },
    #[error(
        "conversation exceeds the model's context limit (about {} of {} tokens) and cannot be summarized to fit; start a new conversation, your existing history remains saved",
        .bytes / BYTES_PER_TOKEN,
        .budget / BYTES_PER_TOKEN
    )]
    ContextLimit { bytes: usize, budget: usize },
    #[error("conversation storage failed ({0})")]
    Storage(StorageFailure),
    #[error("conversation data is inconsistent: {0}")]
    Inconsistent(&'static str),
    #[error("conversation data could not be decoded ({0})")]
    Serialization(JsonFailure),
    #[error("conversation storage could not be opened ({0})")]
    Io(std::io::ErrorKind),
    /// The model could not write a title; the conversation keeps its current one.
    #[error("{0}")]
    TitleFailed(crate::ProviderError),
}

impl From<rusqlite::Error> for ChatError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(StorageFailure::from(&error))
    }
}

impl From<serde_json::Error> for ChatError {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialization(JsonFailure::from(&error))
    }
}

impl From<std::io::Error> for ChatError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}
