# 0004: Provider wire formats, OAuth, Keychain, and diagnostics privacy

Status: Accepted

## Context

`halfstep-providers` talks to ChatGPT, OpenAI API, Anthropic, Gemini, and OpenRouter while keeping credentials strictly inside macOS Keychain and ensuring zero private data leaks into logs or error types.

## Decisions

### TLS and provider wire behavior
- **Single rustls ring provider** (`crates/halfstep-providers/src/network.rs`): Every `reqwest::Client` is built through `network::builder()`, which installs `rustls::crypto::ring::default_provider()` once (ignoring the error if already installed) so `reqwest` never panics and no second TLS stack enters the build.
- **Max-tokens cap only for Anthropic** (`crates/halfstep-providers/src/connections.rs`, `crates/halfstep-providers/src/rig_backend.rs`): Anthropic requires an explicit `max_tokens` cap (set to the model's full output limit so long answers are not truncated as incomplete). Other providers omit it because sending a model's full output ceiling can exceed the remaining context window or trigger account credit checks.
- **No assistant prefill on Claude and Gemini** (`crates/halfstep-providers/src/rig_backend.rs`): Claude and Gemini reject or stall on assistant prefill, so resumed partial replies stay as history with a user continuation message rather than a trailing assistant prefill.
- **Thinking-effort and fast-mode quirks** (`crates/halfstep-providers/src/reasoning.rs`, `crates/halfstep-providers/src/fast_mode.rs`): Rig refuses `ReasoningEffort::Off` for models whose catalog says thinking cannot be disabled, and Gemini's Interactions API accepts thinking levels only (never `Off` or token budgets). Fast mode matches by catalog ID so dated snapshots of preview models are excluded, and omits Claude's legacy beta header because Opus 5.5 no longer requires it.
- **Image support validation** (`crates/halfstep-providers/src/rig_backend.rs`): Halfstep rejects images on unsupported models before calling Rig, because Rig otherwise silently replaces unsupported images with an omission placeholder.
- **OpenRouter zero data retention** (`crates/halfstep-providers/src/rig_backend.rs`, `crates/halfstep-providers/src/connections.rs`): One opt-in setting covers every OpenRouter request, since there is one key. `rig_backend::send` is the only place that adds it, and it always sends `provider.zdr: true` with `provider.data_collection: "deny"`. `Connections` reads the setting once per reply, title, summary, or suggestion, so a fast-sibling retry cannot drop it. Routing preferences do not cover OpenRouter's PDF parser, whose automatic mode can use Mistral OCR, so protected requests with a PDF pin `file-parser` to `native` and fail on models that cannot read it. A 404 or 503 cannot prove why no route was found, and the provider's error text is never read, so the message only suggests the setting as a cause, and the failure kind is unchanged.
- **Strict stream termination** (`crates/halfstep-providers/src/rig_backend.rs`): Rig's stream finish rejects transport EOF without a protocol terminal event, and a paused server-tool loop is treated as an incomplete stop rather than a completed reply.
- **Model version parsing and citation URLs** (`crates/halfstep-providers/src/suggestions.rs`, `crates/halfstep-providers/src/web.rs`): Suggestion model version parsing stops at a date suffix (so `gpt-5-nano-2025-08-07` parses as version 5). Citation links wrap URLs in angle brackets safely because `url::Url` percent-encodes `<`, `>`, and spaces.

### OAuth and Keychain concurrency
- **Separate vault and renewal locks** (`crates/halfstep-providers/src/connections.rs`): Keychain reads/writes serialize on one lock while OAuth token renewal network I/O uses its own mutex so network waits do not block unrelated credential operations.
- **Minimal credential scope and fast-path cache** (`crates/halfstep-providers/src/oauth.rs`): Login and renewal transactions extract only the host ID and the single account needed, leaving all other tokens and API keys inside the vault transaction. A valid, non-expiring cached access token skips spawning a credential task, acquiring the renewal mutex, and paying a Keychain IPC round-trip.
- **Rotating refresh tokens and JWKS rotation** (`crates/halfstep-providers/src/oauth.rs`): Verification keys (JWKS) are fetched before spending a rotating refresh token, and signature verification retries once with freshly fetched keys in case the provider rotated JWKS. If saving the renewed token to Keychain fails after exchange, the in-flight request still receives the renewed token (because the old refresh token may already be spent), and the in-memory cache entry is dropped so later turns reload rather than re-spending a dead token.

### Diagnostics and error redaction
- **No parent spans on diagnostics** (`crates/halfstep-core/src/failure.rs`): Diagnostic tracing events specify `parent: None` because a caller's span can carry request data even when the event's own fields are allowlisted.
- **No error source retention** (`crates/halfstep-core/src/session.rs`): `ChatError` conversions from `rusqlite`, `serde_json`, and `std::io` retain only typed codes, categories, or positions and never store `source()`, because underlying error strings can quote stored conversation text.
