//! Durable, portable chat sessions with explicit queue and cancellation control.
//!
//! This crate owns local conversations independently of GPUI, AppKit, Rig, and
//! provider-specific history. It runs no capture, audio, client-side tools, or
//! retrieval. Besides replies, it asks a model only for context summaries and
//! conversation titles; for next-message suggestions it builds the request and reads
//! the answer, but the app sends it. Replies may
//! use the provider's own web tools ([`WebAccess::Search`]): their steps stream as
//! [`StreamEvent::Web`] into a run's unsaved activity, and cited pages are saved with
//! the run. History stays on disk until the user deletes a conversation.
//!
//! # Integration
//!
//! The application owns a Tokio runtime with time and I/O drivers and passes its handle
//! and an `Arc<dyn Backend>` to [`ChatEngine::open`]. Opening performs recovery only and
//! never contacts a provider. Open one engine per database path, keep the runtime alive
//! for the engine's lifetime, and await [`ChatEngine::shutdown`] before shutting the
//! runtime down. Shutdown closes the worker only once everything is saved; when it
//! cannot, the engine stays open with its unsaved state, and [`ChatEngine::close`]
//! closes it anyway. Dropping the last handle also closes the worker and checkpoints an
//! active run. A blocking worker owns the SQLite connection, so the UI thread does no
//! database I/O, and there is one active inference run across the engine.
//!
//! Submitting to, resuming, or steering in another conversation stops and pauses the
//! active run, once the command is valid; creating or loading a conversation does not,
//! so a reply keeps streaming while the user looks elsewhere. [`ChatEngine::subscribe`]
//! keeps the latest unread snapshot per conversation and the latest unread
//! [`EngineEvent::ReplyStatus`] across conversations. Treat snapshots as refresh
//! hints and query again when exact state matters. Streamed reply text arrives as
//! [`EngineEvent::ReplyStreamed`], at most about every 33 ms, to append to the latest
//! snapshot; unread text folds into the conversation's unread event. Failures carry a sanitized [`FailureKind`] and an allowlisted
//! [`Diagnostic`], never provider bodies, URLs, headers, credentials, or conversation
//! text.
//!
//! # Accepting input
//!
//! Every accepted message gets a stable ID and is committed with its queue entry and an
//! `accepted` journal record before `submit` returns; the run record and assistant
//! placeholder are committed before the backend starts. The [`ModelSelection`],
//! including the ChatGPT account, belongs to the queued input, so changing the UI's
//! selection never changes accepted work. Plain [`ChatEngine::resume`] keeps it;
//! [`ChatEngine::resume_with_selection`] rebinds only the unfinished batch. The first
//! input titles a default conversation from its first line, at most 60 characters.
//! When its first reply finishes, the model [`Backend::title_model`] names writes a
//! short title from the opening messages, in the background and without moving the
//! conversation in the list; [`ChatEngine::regenerate_title`] asks again. A failed
//! title keeps the first-line one. [`ChatEngine::rename_session`] sets the user's own
//! name, which automatic titles never replace.
//!
//! [`InputMode::Queue`] gives each queued input its own run and reply, in order.
//! [`InputMode::Steer`] stops the active run, keeps its partial reply, and answers the
//! stopped input and the steering messages in one run, adopting the new message's
//! selection; inputs queued with Queue keep waiting and each get their own reply after
//! it. With nothing running or waiting either mode is an ordinary send. Each [`Run`]
//! records its batch, and [`Run::inputs`] reads snapshots from before batching as
//! one-input batches. When a run starts, its inputs move to just above the new reply in
//! the stored transcript, so a queued message reads after the replies it waited for.
//!
//! Queued inputs can be steered now, withdrawn, edited in place, or held while the user
//! edits them. Withdrawing deletes the input's images and pins and blanks its text in
//! every journal record, so exports keep only that it was accepted and withdrawn.
//! Editing an input, updating or removing a pin, and changing the title or chat context
//! likewise clear the text they replace from earlier journal records; exports also hide
//! superseded pins and titles that older builds left there. A held input stops dispatch
//! at that point until it is saved, removed, or released. Holds live only in the worker,
//! so a restart releases them.
//!
//! Stop and provider failure leave the unfinished inputs queued and the conversation
//! paused. Resume retries the same batch; when the earlier attempt left text, the
//! request includes it with a labeled continuation note. A new input also ends the
//! pause and, with Queue or Steer, joins the unfinished batch: one run answers both,
//! and the unfinished inputs adopt the new message's selection. Stop with nothing
//! running and nothing waiting, or Resume with nothing waiting, changes nothing, and
//! withdrawing the last waiting input clears the pause and its error. A queue freed
//! by saving, removing, or releasing a held input while another conversation is
//! replying pauses until Resume. A reply that cannot start, because its record cannot be written or
//! a queued file is missing, pauses the queue with that failure until Resume; only
//! storage errors are also reported as [`EngineEvent::StorageFailed`]. Only
//! [`StreamEvent::Completed`] ends a run successfully: an error or EOF without it fails
//! the run and keeps the partial text. Every internal update carries its [`RunId`], and
//! updates for a run that is no longer current are ignored.
//!
//! # Context
//!
//! Requests carry the conversation's actual executed history: each answered input once,
//! followed by its assistant attempt, with empty attempts left out and the new batch
//! last. Queued inputs are excluded until their turn. An interrupted attempt that later
//! messages follow gets a request-only note that it is incomplete; the stored message
//! never contains it. Standing instructions, the conversation's chat context, pins, and
//! the latest summary lead as labeled system messages.
//!
//! The budget follows the answering model's input limit from
//! `Backend::context_window` (Rig's catalog in the app), or
//! [`DEFAULT_CONTEXT_TOKENS`] when unknown. A request may fill
//! [`DEFAULT_COMPACT_AT_PERCENT`] of it by default before earlier exchanges are
//! summarized. Tokens are estimated at [`BYTES_PER_TOKEN`] UTF-8 bytes, which
//! overstates English so denser scripts stay under the real limit; each image counts
//! its pixels divided by 750, between 85 and 8,464 tokens, and each PDF 3,000 tokens a
//! page. Images and PDFs also share their own encoded-byte budget, [`MAX_CONTEXT_IMAGE_BYTES`]. A reply may hold at most 1 MiB;
//! past that the run fails and keeps its partial text.
//!
//! # Compaction
//!
//! When the next request would not fit, the worker first asks the input's selected
//! model to summarize the oldest finished exchanges, keeping the newest that fit in a
//! quarter of the budget verbatim. The request quotes any earlier summary and a labeled
//! transcript, noting image counts instead of sending image bytes. The summary is held
//! in memory while it streams and saved as a [`Compaction`] only when complete, bounded
//! to an eighth of the budget and 32 KiB; an empty summary is a failure. Later requests
//! send the latest summary followed by every exchange after its boundary. Original
//! messages, images, and runs stay in the snapshot, journal, and exports.
//!
//! Stop, starting work in another conversation, or a credential change cancels a summary
//! and pauses;
//! nothing partial is saved and Resume writes it again. Steering during a summary waits
//! for it. When even summarizing everything eligible would not fit, the input stays
//! queued and the conversation pauses with an error that suggests a new conversation.
//! When the inputs alone would not fit, that error asks for a shorter message or a
//! model with a larger window instead, before anything is summarized.
//!
//! # Storage and recovery
//!
//! SQLite (schema version 9, WAL, `synchronous=FULL`, foreign keys) stores session
//! snapshots, a journal that only withdrawal and replaced text rewrite, and image blobs in their own table. Session rows
//! keep picker columns apart from snapshots, so listing never reads transcripts. Migration from versions
//! 0 to 8 runs in one transaction and is one-way; a newer schema is rejected before any
//! change. Streaming text is checkpointed every 500 ms as `output_delta` journal rows; a
//! full snapshot advances a watermark that absorbs and deletes earlier deltas, so
//! loading replays each delta once. A crash can lose text received since the last checkpoint, never an
//! acknowledged input. A failed write instead stops the run, reports
//! [`EngineEvent::StorageFailed`], and keeps the conversation's interrupted, paused
//! state in memory; the next change to that conversation, its export, or shutdown writes
//! it first. Shutdown returns the error while it still cannot and keeps the state for
//! another try; only [`ChatEngine::close`] or dropping every handle discards it.
//!
//! Recovery visits only conversations with pending inputs or unprojected output, marks
//! running attempts interrupted, keeps partial text, and pauses. Nothing restarts
//! without an explicit Resume. Export is versioned JSON with the snapshot, journal, and
//! encoded images, read over its own connection so it holds up no other command. Delete removes a conversation's rows through a foreign-key cascade;
//! it does not touch saved exports or wipe the disk. Credentials never enter this
//! database.

mod backend;
mod compaction;
mod context;
mod failure;
mod images;
mod journal;
mod session;
mod store;
mod suggestion;
mod text_attachments;
mod title;
mod worker;

pub use backend::{
    Backend, BackendFuture, ChatRequest, ChatStream, ContextMessage, CredentialId, ModelSelection,
    Provider, ProviderError, ReasoningEffort, RequestPurpose, Role, Speed, StreamEvent, WebAccess,
    WebActivity, WebSource,
};
pub use failure::{
    BackendError, Diagnostic, Failure, FailureKind, JsonCategory, JsonFailure, Operation,
    ProviderCode, StorageFailure, Transport,
};
pub use images::{
    ImageAttachment, ImageInput, MAX_CONTEXT_IMAGE_BYTES, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION,
    MAX_IMAGE_PIXELS, MAX_IMAGES_PER_MESSAGE, MAX_PDF_BYTES, MAX_PDF_PAGES, PDF_MIME_TYPE,
    describe_attachments, inspect_image,
};
pub use session::{
    AcceptedInput, BYTES_PER_TOKEN, ChatError, Compaction, ContextManifest, ContextUsage,
    DEFAULT_COMPACT_AT_PERCENT, DEFAULT_CONTEXT_TOKENS, EngineConfig, EngineEvent, EngineSettings,
    ImageId, InputMode, MAX_COMPACT_AT_PERCENT, MAX_INSTRUCTIONS_BYTES, MIN_COMPACT_AT_PERCENT,
    Message, MessageId, MessageStatus, ModelEffort, PendingInput, Run, RunId, RunStatus, SessionId,
    SessionSnapshot, SessionSummary, WorkingState, WorkingStateKind, context_budget_bytes,
};
pub use suggestion::{
    MAX_SUGGESTION_CHARS, next_message_request, read_suggestion, suggestion_anchor,
    suggestion_origin,
};
pub use text_attachments::{
    AttachedText, MAX_TEXT_ATTACHMENT_BYTES, MessageParts, compose_message, split_message,
};
pub use title::{DEFAULT_TITLE, MAX_TITLE_CHARS};
pub use worker::ChatEngine;

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ChatEngine>();
    assert_send_sync::<SessionSnapshot>();
    assert_send_sync::<ChatError>();
    assert_send_sync::<BackendError>();
};
