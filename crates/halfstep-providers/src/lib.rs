//! Explicit provider connections, protected credentials, and cancelable streaming inference.
//!
//! ChatGPT plan usage is the default, through the documented
//! [Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source)
//! flow and direct Responses requests. OpenAI, Anthropic, Gemini, and OpenRouter API keys
//! are explicit alternatives through Rig. A failed sign-in, missing key, unavailable model,
//! or usage limit never switches to another, separately billed provider; changing
//! providers is always the user's choice. Models come from each account's live
//! catalog, and no entitlement is assumed at startup.
//!
//! # Connections and credentials
//!
//! [`Connections`] implements the core's `Backend` and is shared with the Connections
//! screen. Constructing it reads no Keychain item and contacts no provider: credentials
//! are read only for an explicit settings or inference action, keys are saved only on
//! Save API key, and model discovery is its own action. Every credential (access,
//! refresh, and ID tokens, API keys, the host ID, account registrations) lives in one
//! login-keychain item, service `dev.exsesx.halfstep`, account
//! `provider-credentials-v1`, trusted by the app's code signature. Settings and the
//! chat database never hold credentials, and secret-bearing types redact `Debug`.
//! Credential writes and token renewal are serialized and run to completion once
//! started, so Stop cannot lose a rotated token; [`Connections::settle_credentials`]
//! lets shutdown wait for them. A caller that stops waiting early can still exit
//! after the server rotated a refresh token and before it was saved, which costs a
//! new sign-in.
//!
//! # ChatGPT
//!
//! Sign-in is browser OAuth with PKCE S256, state, and an OIDC nonce on a `127.0.0.1`
//! loopback callback. The first registration uses `dynamic_agent_client` with the name
//! hint Halfstep; the issued client ID is saved for later sign-ins. The ID token is
//! verified with `openidconnect` against freshly fetched discovery and JWKS data, and
//! an identity-only grant stays signed in but cannot run inference. Each queued request
//! keeps the account registration it was accepted with, so switching the picker cannot
//! move queued usage to another account. Sign-out attempts remote revocation and
//! removes the selected local account and its tokens.
//!
//! Requests go to `/v1/responses` with `store:false`, `stream:true`, and the full
//! history in `input`; leading system messages become `instructions`, later system
//! messages stay in place as developer input, and fields the
//! [preview rejects](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)
//! are omitted. Only `response.completed` ends a reply successfully; EOF,
//! `response.incomplete`, and late usage errors fail it and keep the partial text.
//! Rig streams likewise succeed only after `finish()` accepts a terminal event. No
//! reply is retried automatically. Titles and suggestions retry an unavailable fast
//! sibling once on the chat model, before any output and on the same account.
//!
//! # Provider details
//!
//! - Anthropic replies use live catalog output limits, then bundled model or family
//!   defaults (128,000 output tokens for an unknown model). Resume keeps the partial
//!   reply and adds a labeled continuation request instead of assistant prefill, which
//!   current Claude models reject; OpenRouter uses the same shape.
//! - Only replies use prompt caching. Anthropic and OpenRouter send a five-minute
//!   `cache_control`; the OpenAI API caches automatically with the conversation ID as
//!   `prompt_cache_key`; ChatGPT and Gemini cache automatically and are sent neither field.
//!   Anthropic message threads are not used: compaction, pins, and resume rewrite the
//!   request. Each reply logs its token counts, including cached input, to diagnostics.
//! - Search the web attaches the provider's own tools to replies only: Anthropic
//!   `web_search` and `web_fetch` (three uses each, pages capped at 20,000 tokens),
//!   OpenAI and ChatGPT `web_search`, Gemini `google_search` and `url_context`, nothing
//!   for OpenRouter. The definitions never change between replies, so they keep the cached
//!   prefix stable. Anthropic's `pause_turn` fails the reply as incomplete rather than
//!   reading as a stop.
//! - Fast mode, offered by [`supports_fast_mode`] for documented supported families
//!   and bundled models, adds `service_tier: "priority"` for OpenAI and ChatGPT and `speed: "fast"`
//!   for current Claude Fable and Opus models. Only replies run fast, and different speeds do not share a
//!   prompt cache.
//! - A reply's thinking effort, from the levels [`reasoning_levels`] offers, goes as
//!   Rig's reasoning option for the API providers (with Gemini 4's `xhigh` forwarded in
//!   `generation_config.thinking_level`) and as `reasoning.effort` for ChatGPT, with Off
//!   spelled `none`. A level the model no longer accepts sends nothing, and only replies
//!   carry one.
//! - PDFs go natively, as text and page images the model reads: an Anthropic or Gemini
//!   `document` block, or an OpenAI and ChatGPT `input_file` named `document.pdf`, so
//!   the user's file name stays local as image names do. OpenRouter gets the file and
//!   picks its own engine: the model reads it natively where it can, and otherwise
//!   OpenRouter runs Mistral OCR, billed per page to the user's account, which keeps
//!   scans and tables for every model.
//! - Zero data retention is a request setting only on OpenRouter.
//!   [`Connections::set_openrouter_zero_data_retention`] adds `provider.zdr: true` and
//!   `provider.data_collection: "deny"` to every request, whatever its purpose, and
//!   limits PDFs to the `native` engine. Off sends neither field, so the account's own
//!   privacy settings apply. OpenAI and Anthropic offer it only by agreement;
//!   `store:false` does not replace one.
//! - Next-message suggestions and conversation titles use the connection's fast
//!   sibling model from the loaded account catalog ([`Connections::suggestion_model`]), with reasoning off or at its lowest level
//!   and a small output limit where the API accepts one. Titles reach the core's
//!   `Backend` as `RequestPurpose::Title`.
//!
//! Tests run the real Rig encoders, a local mock HTTP server for the Responses adapter,
//! OAuth callbacks, and signed test ID tokens (using an ephemeral in-memory key). They use
//! a memory credential vault and never read real credentials or
//! make live inference calls, so sign-in, token rotation, revocation, and API-key
//! inference are checked by hand.

mod catalog;
mod connections;
mod context_windows;
mod credentials;
mod fast_mode;
mod favicons;
mod images;
mod network;
mod oauth;
mod reasoning;
mod responses;
mod rig_backend;
mod suggestions;
mod web;

pub use catalog::ModelMetadata;
pub use connections::{
    AvailableModel, ConnectionOverview, ConnectionStatus, Connections, SavedAccount,
};
pub use context_windows::context_window;
pub use fast_mode::supports_fast_mode;
pub use favicons::Favicons;
pub use oauth::PendingLogin;
pub use reasoning::{ReasoningLevels, reasoning_levels};

use halfstep_core::{BackendError, FailureKind, Transport};

/// A finished reply's token counts, as far as the provider reported them.
struct TokenUsage {
    input: Option<u64>,
    cached_input: Option<u64>,
    cache_writes: Option<u64>,
    output: Option<u64>,
}

/// Records a reply's token counts, so prompt-cache hits can be checked.
///
/// Counts only: no model, text, or identifier.
fn emit_usage(usage: TokenUsage) {
    tracing::info!(
        target: "halfstep::diagnostics",
        parent: None,
        input_tokens = usage.input,
        cached_input_tokens = usage.cached_input,
        cache_creation_input_tokens = usage.cache_writes,
        output_tokens = usage.output,
        "reply usage"
    );
}

fn failure(kind: FailureKind, message: impl Into<String>) -> BackendError {
    BackendError::new(kind, message)
}

fn network_failure(error: &reqwest::Error) -> BackendError {
    unreachable_provider(transport(error))
}

fn unreachable_provider(transport: Transport) -> BackendError {
    transport_failure(transport).retryable()
}

fn transport_failure(transport: Transport) -> BackendError {
    failure(
        FailureKind::Network,
        "The provider could not be reached. Check your connection and try again.",
    )
    .with_transport(transport)
}

/// Classifies a transport failure without keeping its message, which can include the URL.
fn transport(error: &reqwest::Error) -> Transport {
    if error.is_timeout() {
        Transport::Timeout
    } else if error.is_connect() {
        Transport::Connect
    } else if error.is_redirect() {
        Transport::Redirect
    } else if error.is_body() {
        Transport::Body
    } else if error.is_decode() {
        Transport::Decode
    } else if error.is_request() {
        Transport::Request
    } else {
        Transport::Other
    }
}
