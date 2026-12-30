//! Portable provider requests and an explicitly terminated text stream.

use std::future::Future;
use std::pin::Pin;

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{BackendError, ImageInput, RunId, SessionId};

/// A supported inference connection, independent of its credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Provider {
    ChatGpt,
    OpenAi,
    Anthropic,
    Gemini,
    OpenRouter,
}

impl Provider {
    /// Every provider, in the order connection lists and model menus show them.
    pub const ALL: [Self; 5] = [
        Self::ChatGpt,
        Self::OpenAi,
        Self::Anthropic,
        Self::Gemini,
        Self::OpenRouter,
    ];

    /// The provider's name as people see it.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::OpenAi => "OpenAI API",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::OpenRouter => "OpenRouter",
        }
    }
}

/// Identifies one provider credential revision without exposing its value.
///
/// Each value is a fresh non-secret random UUID. It is kept only in memory and
/// never serialized into conversations, journals, or exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CredentialId(Uuid);

impl CredentialId {
    /// Creates a new, unique credential identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for CredentialId {
    fn default() -> Self {
        Self::new()
    }
}

/// A model identifier belonging to one connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub provider: Provider,
    pub model: String,
    /// Provider-supplied label for display only; requests always use `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The exact registered ChatGPT account, never an active-account fallback.
    #[serde(default)]
    pub account_id: Option<String>,
}

impl ModelSelection {
    /// Whether both selections send the same requests: the same provider, model and
    /// account. The display name is ignored.
    #[must_use]
    pub fn same_target(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.model == other.model
            && self.account_id == other.account_id
    }
}

impl Default for ModelSelection {
    fn default() -> Self {
        Self {
            provider: Provider::ChatGpt,
            model: String::new(),
            display_name: None,
            account_id: None,
        }
    }
}

/// The instruction authority of one context message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    System,
    User,
    Assistant,
}

/// One actual history message or an explicitly labeled application instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMessage {
    pub role: Role,
    pub content: String,
    /// Encoded images belonging to this exact history message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageInput>,
}

/// What a request is for, which decides provider-side settings such as prompt caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestPurpose {
    /// A reply in the conversation; the next reply resends the same history.
    #[default]
    Reply,
    /// A one-shot summary of earlier exchanges.
    Summary,
    /// A one-shot next-message suggestion.
    Suggestion,
    /// A one-shot conversation title, sent to the model [`Backend::title_model`] chose.
    Title,
}

/// How fast the provider runs a reply.
///
/// Fast runs the same model at a higher price where the connection offers it, such
/// as OpenAI's Fast service tier or Claude's fast mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Speed {
    #[default]
    Standard,
    Fast,
}

/// How hard a model thinks before it replies.
///
/// Which levels a model accepts depends on the model and its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// No thinking, where the model can turn it off.
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    /// Every level, lightest first.
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    /// The level's name as people see it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Minimal",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "Extra high",
            Self::Max => "Max",
        }
    }
}

/// Whether replies may use the provider's own web tools.
///
/// The provider runs them; Halfstep itself never requests a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WebAccess {
    #[default]
    Off,
    /// Search the web and read pages, where the connection offers it.
    Search,
}

/// What a provider-run web tool is doing during a reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebActivity {
    /// Running a search, with the query when the provider reports it.
    Searching { query: Option<String> },
    /// Opening one page.
    Reading { url: String },
}

/// A web page a reply cited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSource {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// An immutable request built from application-owned conversation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub selection: ModelSelection,
    /// Automatic titles and suggestions inherit the reply's credential revision.
    /// Backends that bind a provider must reject missing or stale revisions.
    pub credential_id: Option<CredentialId>,
    pub messages: Vec<ContextMessage>,
    pub purpose: RequestPurpose,
    /// Provider web tools for this request; only replies attach them.
    pub web: WebAccess,
    /// Only replies run fast; summaries and suggestions keep the standard speed.
    pub speed: Speed,
    /// The reply's thinking effort, or `None` for the provider's default. Titles,
    /// summaries, and suggestions never carry one.
    pub effort: Option<ReasoningEffort>,
}

/// Provider output, requiring an explicit successful terminal event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
    /// A provider-run web tool started a step.
    Web(WebActivity),
    /// The reply cited a page.
    Cited(WebSource),
    Completed {
        finish_reason: Option<String>,
    },
}

/// A presentable connection failure; credentials must never be included.
///
/// Inference reports the categorized [`BackendError`], which converts into this type.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ProviderError {
    pub message: String,
    pub retryable: bool,
}

/// A stream owned by the session worker and dropped when the run is canceled.
pub type ChatStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, BackendError>> + Send>>;

/// The future establishing a provider stream.
pub type BackendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ChatStream, BackendError>> + Send + 'a>>;

/// Establishes text streams without owning conversation history or running tools.
pub trait Backend: Send + Sync + 'static {
    /// Starts one request. Dropping the returned future or stream cancels local work.
    ///
    /// # Errors
    /// Returns connection, authentication, request, or provider errors.
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_>;

    /// The most input tokens `selection` accepts in one request, when known.
    ///
    /// Requests are summarized to stay under this. Unknown models use
    /// [`DEFAULT_CONTEXT_TOKENS`](crate::DEFAULT_CONTEXT_TOKENS).
    fn context_window(&self, _selection: &ModelSelection) -> Option<usize> {
        None
    }

    /// The credential revision currently configured for `provider`.
    ///
    /// Return a stable ID until the credential changes, or `None` for providers
    /// without revision tracking. Check it on each attempt, including retries.
    fn credential_id(&self, _provider: Provider) -> Option<CredentialId> {
        None
    }

    /// The model that titles conversations answered by `chat`, or `None` to keep
    /// first-line titles and send no title requests.
    ///
    /// Requests for it arrive at [`Backend::stream`] with [`RequestPurpose::Title`].
    fn title_model(&self, _chat: &ModelSelection) -> Option<ModelSelection> {
        None
    }
}
