use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use futures_util::StreamExt;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::compaction::{self, Prepared};
use crate::context::{self, next_batch};
use crate::journal::JournalEvent;
use crate::store::Store;
use crate::title::{self, conversation_title};
use crate::{
    AcceptedInput, Backend, BackendError, ChatError, ChatRequest, Compaction,
    DEFAULT_CONTEXT_TOKENS, DEFAULT_TITLE, EngineConfig, EngineEvent, EngineSettings, Failure,
    FailureKind, ImageAttachment, ImageId, ImageInput, InputMode, MAX_CONTEXT_IMAGE_BYTES,
    MAX_INSTRUCTIONS_BYTES, Message, MessageId, MessageStatus, ModelEffort, ModelSelection,
    Operation, PendingInput, ProviderError, ReasoningEffort, RequestPurpose, Role, Run, RunId,
    RunStatus, SessionId, SessionSnapshot, SessionSummary, Speed, StreamEvent, WebAccess,
    WebActivity, WebSource, WorkingState, WorkingStateKind, context_budget_bytes,
};

/// Bounds commands and provider deltas without blocking the UI thread.
const COMMAND_CAPACITY: usize = 64;
/// Persists partial output at most twice per second, plus every terminal transition.
const CHECKPOINT_INTERVAL: Duration = Duration::from_millis(500);
/// Streamed text is passed on at most this often, about the pace at which the app
/// reveals it, so a fast stream costs one event per frame rather than per token.
const STREAM_BATCH_INTERVAL: Duration = Duration::from_millis(33);

type Reply<T> = Sender<Result<T, ChatError>>;

enum Command {
    Create(String, Reply<SessionSnapshot>),
    List(Reply<Vec<SessionSummary>>),
    Load(SessionId, Reply<SessionSnapshot>),
    Image(SessionId, ImageId, Reply<ImageInput>),
    Submit {
        id: SessionId,
        text: String,
        mode: InputMode,
        selection: ModelSelection,
        images: Vec<ImageInput>,
        reply: Reply<AcceptedInput>,
    },
    Stop(SessionId, Reply<SessionSnapshot>),
    Resume(SessionId, Option<ModelSelection>, Reply<SessionSnapshot>),
    Pin(SessionId, MessageId, String, Reply<SessionSnapshot>),
    Unpin(SessionId, MessageId, Reply<SessionSnapshot>),
    SetChatContext(SessionId, Option<String>, Reply<SessionSnapshot>),
    RemoveQueued(SessionId, MessageId, Reply<SessionSnapshot>),
    EditPending(SessionId, MessageId, String, Reply<SessionSnapshot>),
    Hold(SessionId, MessageId, Reply<()>),
    Release(SessionId, MessageId, Reply<()>),
    SteerNow(SessionId, MessageId, Reply<SessionSnapshot>),
    Delete(SessionId, Reply<()>),
    Export(SessionId, Reply<String>),
    Subscribe(Reply<Receiver<EngineEvent>>),
    Configure(EngineSettings, Reply<()>),
    RegenerateTitle(SessionId, Reply<SessionSnapshot>),
    Rename(SessionId, String, Reply<SessionSnapshot>),
    Shutdown(Reply<()>),
    Close(Reply<()>),
    Provider(RunId, ProviderUpdate),
    /// The title request with this identity finished; `None` means the model wrote
    /// nothing usable.
    Titled(SessionId, RunId, Result<Option<String>, BackendError>),
}

/// How an active reply ended. Only a failure carries an error.
enum Ending {
    Complete,
    Stopped,
    Interrupted,
    Failed(BackendError),
}

impl Ending {
    fn status(&self) -> RunStatus {
        match self {
            Self::Complete => RunStatus::Complete,
            Self::Stopped => RunStatus::Stopped,
            Self::Interrupted => RunStatus::Interrupted,
            Self::Failed(_) => RunStatus::Failed,
        }
    }
}

/// Which pending inputs the next run answers together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Batch {
    /// Retry the unfinished batch at the front of the queue, otherwise answer one input.
    Next,
    /// Answer every pending input up to and including this one, as steering does.
    Through(MessageId),
}

enum ProviderUpdate {
    Delta(String),
    Web(WebActivity),
    Cited(WebSource),
    Checkpoint,
    Complete,
    Failed(BackendError),
}

struct HandleState {
    commands: Sender<Command>,
}

impl Drop for HandleState {
    fn drop(&mut self) {
        self.commands.close();
    }
}

/// A cloneable command handle; all database work runs on a blocking Tokio worker.
#[derive(Clone)]
pub struct ChatEngine {
    inner: Arc<HandleState>,
}

impl std::fmt::Debug for ChatEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ChatEngine").finish_non_exhaustive()
    }
}

impl ChatEngine {
    /// Opens durable history without starting any provider work.
    ///
    /// # Errors
    /// Returns storage errors or a closed runtime worker. Open only one engine per database path.
    pub async fn open(
        path: impl AsRef<Path>,
        backend: Arc<dyn Backend>,
        runtime: &Handle,
    ) -> Result<Self, ChatError> {
        Self::open_with_config(path, backend, runtime, EngineConfig::default()).await
    }

    /// Opens history with an explicit context and response byte budget.
    ///
    /// # Errors
    /// Returns storage errors or a closed runtime worker.
    pub async fn open_with_config(
        path: impl AsRef<Path>,
        backend: Arc<dyn Backend>,
        runtime: &Handle,
        config: EngineConfig,
    ) -> Result<Self, ChatError> {
        let path = path.as_ref().to_owned();
        let (commands, receiver) = async_channel::bounded(COMMAND_CAPACITY);
        let (ready, initialized) = async_channel::bounded(1);
        let worker_commands = commands.clone();
        let engine = Self {
            inner: Arc::new(HandleState { commands }),
        };
        let runtime = runtime.clone();

        runtime.clone().spawn_blocking(move || {
            let result = Store::open(&path).and_then(|store| {
                let mut worker = Worker {
                    store,
                    backend,
                    runtime,
                    config,
                    commands: worker_commands,
                    active: None,
                    subscribers: Vec::new(),
                    held: HashMap::new(),
                    instructions: String::new(),
                    fast_models: Vec::new(),
                    reasoning_efforts: Vec::new(),
                    titles: HashMap::new(),
                    unsaved: HashMap::new(),
                };
                worker.recover()?;

                Ok(worker)
            });

            match result {
                Ok(mut worker) => {
                    if ready.send_blocking(Ok(())).is_ok()
                        && let Some((reply, result)) = worker.run(receiver)
                    {
                        respond(reply, result.and(worker.close()));
                    }
                }
                Err(error) => {
                    let _ = ready.send_blocking(Err(error));
                }
            }
        });

        initialized.recv().await.map_err(|_| ChatError::Closed)??;

        Ok(engine)
    }

    async fn request<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Result<T, ChatError> {
        let (reply, response) = async_channel::bounded(1);
        self.inner
            .commands
            .send(command(reply))
            .await
            .map_err(|_| ChatError::Closed)?;

        response.recv().await.map_err(|_| ChatError::Closed)?
    }

    /// Creates a new, empty conversation without importing another session's context.
    ///
    /// # Errors
    /// Returns storage errors or a closed worker.
    pub async fn create_session(&self, title: String) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Create(title, reply)).await
    }

    /// Lists retained conversations, newest first.
    ///
    /// # Errors
    /// Returns storage errors or a closed worker.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, ChatError> {
        self.request(Command::List).await
    }

    /// Loads one conversation, including the current uncheckpointed partial response.
    ///
    /// # Errors
    /// Returns not found, storage, or closed-worker errors.
    pub async fn session(&self, id: SessionId) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Load(id, reply)).await
    }

    /// Loads one encoded image belonging to this conversation for an explicit preview.
    ///
    /// # Errors
    /// Returns image-not-found, storage, or closed-worker errors.
    pub async fn image(&self, session: SessionId, image: ImageId) -> Result<ImageInput, ChatError> {
        self.request(|reply| Command::Image(session, image, reply))
            .await
    }

    /// Commits an input before acknowledging it or starting provider execution.
    ///
    /// # Errors
    /// Returns validation, not found, storage, or closed-worker errors.
    pub async fn submit(
        &self,
        id: SessionId,
        text: String,
        mode: InputMode,
        selection: ModelSelection,
    ) -> Result<AcceptedInput, ChatError> {
        self.submit_with_images(id, text, mode, selection, Vec::new())
            .await
    }

    /// Atomically commits input and encoded images before acknowledging or starting inference.
    ///
    /// Image-only input is allowed. Images are limited independently of the text budget.
    ///
    /// # Errors
    /// Returns input/image validation, not found, storage, or closed-worker errors.
    pub async fn submit_with_images(
        &self,
        id: SessionId,
        text: String,
        mode: InputMode,
        selection: ModelSelection,
        images: Vec<ImageInput>,
    ) -> Result<AcceptedInput, ChatError> {
        self.request(|reply| Command::Submit {
            id,
            text,
            mode,
            selection,
            images,
            reply,
        })
        .await
    }

    /// Cancels the active run, checkpoints its partial output, and pauses the queue.
    ///
    /// # Errors
    /// Returns not found, storage, or closed-worker errors.
    pub async fn stop(&self, id: SessionId) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Stop(id, reply)).await
    }

    /// Explicitly resumes this conversation's retained unfinished request and queue.
    ///
    /// # Errors
    /// Returns not found, storage, or closed-worker errors.
    pub async fn resume(&self, id: SessionId) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Resume(id, None, reply)).await
    }

    /// Explicitly changes the unfinished request's connection/model and resumes it.
    ///
    /// Other queued inputs retain their accepted selections. An active attempt at
    /// this request is canceled before its replacement selection is committed.
    ///
    /// # Errors
    /// Returns validation, not found, storage, or closed-worker errors.
    pub async fn resume_with_selection(
        &self,
        id: SessionId,
        selection: ModelSelection,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Resume(id, Some(selection), reply))
            .await
    }

    /// Adds or updates one pin per source, collapsing any legacy duplicate pins.
    ///
    /// # Errors
    /// Returns validation, not found, storage, or closed-worker errors.
    pub async fn pin(
        &self,
        id: SessionId,
        source: MessageId,
        text: String,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Pin(id, source, text, reply))
            .await
    }

    /// Removes all pins for this source without changing messages or active inference.
    ///
    /// The updated working state applies to future requests. An absent pin is a no-op.
    ///
    /// # Errors
    /// Returns not found, storage, or closed-worker errors.
    pub async fn unpin(
        &self,
        id: SessionId,
        source: MessageId,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Unpin(id, source, reply))
            .await
    }

    /// Sets or clears what this conversation is for, sent before every later reply.
    ///
    /// Blank text clears it. A reply already running keeps the context it was sent.
    ///
    /// # Errors
    /// Returns a too-long, not found, storage, or closed-worker error.
    pub async fn set_chat_context(
        &self,
        id: SessionId,
        text: Option<String>,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::SetChatContext(id, text, reply))
            .await
    }

    /// Withdraws a queued input that no run has started answering, removing it from
    /// history: its images are deleted and its text is blanked in the journal, so no
    /// later export contains it. A first-line title taken from it is replaced with the
    /// next user message's, or the new-conversation title when none is left.
    ///
    /// # Errors
    /// Returns not-queued, not found, storage, or closed-worker errors.
    pub async fn remove_queued(
        &self,
        id: SessionId,
        message: MessageId,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::RemoveQueued(id, message, reply))
            .await
    }

    /// Replaces the text of a queued input that no run has started, keeping its queue
    /// position, selection, and images.
    ///
    /// # Errors
    /// Returns already-sent, not-queued, empty-input, not found, storage, or
    /// closed-worker errors.
    pub async fn edit_pending(
        &self,
        id: SessionId,
        message: MessageId,
        text: String,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::EditPending(id, message, text, reply))
            .await
    }

    /// Holds a queued input while the user edits it, replacing any other hold in
    /// this conversation.
    ///
    /// No run starts that would include the held input or anything queued after it;
    /// earlier inputs still run, including one a replaced hold kept waiting.
    /// [`ChatEngine::release_pending`] resumes dispatch, as does saving the edit with
    /// [`ChatEngine::edit_pending`] or removing the input. Holds are not saved.
    ///
    /// # Errors
    /// Returns already-sent, not-queued, not found, storage, or closed-worker errors.
    pub async fn hold_pending(&self, id: SessionId, message: MessageId) -> Result<(), ChatError> {
        self.request(|reply| Command::Hold(id, message, reply))
            .await
    }

    /// Ends the hold on `message` and resumes dispatch. A hold that has since moved
    /// to another input stays, so a late release cannot free the row being edited.
    ///
    /// # Errors
    /// Returns storage or closed-worker errors.
    pub async fn release_pending(
        &self,
        id: SessionId,
        message: MessageId,
    ) -> Result<(), ChatError> {
        self.request(|reply| Command::Release(id, message, reply))
            .await
    }

    /// Steers with a queued input: stops the active run, keeping its partial reply,
    /// and answers every pending input up to and including this one together.
    ///
    /// # Errors
    /// Returns not-queued, not found, storage, or closed-worker errors.
    pub async fn steer_now(
        &self,
        id: SessionId,
        message: MessageId,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::SteerNow(id, message, reply))
            .await
    }

    /// Deletes the session snapshot and its journal, canceling an active run first.
    ///
    /// # Errors
    /// Returns not found, storage, or closed-worker errors.
    pub async fn delete_session(&self, id: SessionId) -> Result<(), ChatError> {
        self.request(|reply| Command::Delete(id, reply)).await
    }

    /// Exports retained history, working state, and the local journal as JSON.
    ///
    /// # Errors
    /// Returns not found, storage, serialization, or closed-worker errors.
    pub async fn export_session(&self, id: SessionId) -> Result<String, ChatError> {
        self.request(|reply| Command::Export(id, reply)).await
    }

    /// Subscribes to notifications; an unread snapshot is replaced by a newer one for
    /// the same conversation. Independently, only the latest unread
    /// [`EngineEvent::ReplyStatus`] is retained across all conversations.
    ///
    /// # Errors
    /// Returns a closed-worker error.
    pub async fn subscribe(&self) -> Result<Receiver<EngineEvent>, ChatError> {
        self.request(Command::Subscribe).await
    }

    /// Applies the app's settings from the next request; one already running keeps
    /// its budget, tools, instructions, speed and effort.
    ///
    /// # Errors
    /// Returns a too-long error, changing nothing, or a closed-worker error.
    pub async fn configure(&self, settings: EngineSettings) -> Result<(), ChatError> {
        self.request(|reply| Command::Configure(settings, reply))
            .await
    }

    /// Asks the connection's title model for a new title, replacing the current one.
    ///
    /// Joins a title request already running for this conversation. A new request
    /// uses the latest reply's connection and ChatGPT account, or the current API
    /// key for that provider. See [`Backend::title_model`]. The title also arrives
    /// as an [`EngineEvent::SessionChanged`] without moving the conversation in the list.
    ///
    /// # Errors
    /// Returns a title failure, keeping the current title, or a not found, storage,
    /// or closed-worker error.
    pub async fn regenerate_title(&self, id: SessionId) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::RegenerateTitle(id, reply))
            .await
    }

    /// Names the conversation as the user wrote it, on one line and at most
    /// [`MAX_TITLE_CHARS`](crate::MAX_TITLE_CHARS) characters.
    ///
    /// The name sticks: automatic titles never replace it, and a title request
    /// already running is canceled, answering any regeneration waiting on it with
    /// this name. Regenerating later replaces it. The conversation keeps its place in
    /// the list.
    ///
    /// # Errors
    /// Returns an empty-title, not found, storage, or closed-worker error.
    pub async fn rename_session(
        &self,
        id: SessionId,
        title: String,
    ) -> Result<SessionSnapshot, ChatError> {
        self.request(|reply| Command::Rename(id, title, reply))
            .await
    }

    /// Checkpoints and stops local work before the owning runtime shuts down.
    ///
    /// The worker closes only when everything is saved. When a write still fails, the
    /// active run stays stopped and the worker keeps its unsaved state and serves
    /// commands, so shutdown or an export can be tried again.
    ///
    /// # Errors
    /// Returns storage errors or an already-closed worker.
    pub async fn shutdown(&self) -> Result<(), ChatError> {
        self.request(Command::Shutdown).await
    }

    /// Saves what it can, like [`Self::shutdown`], then closes the worker even when a
    /// write fails, discarding the state it could not save.
    ///
    /// # Errors
    /// Returns the storage error that lost unsaved state, or an already-closed worker.
    pub async fn close(&self) -> Result<(), ChatError> {
        self.request(Command::Close).await
    }
}

struct ActiveRun {
    session: SessionSnapshot,
    run_id: RunId,
    task: JoinHandle<()>,
    work: Work,
}

/// What an active provider stream produces.
enum Work {
    /// A visible assistant reply.
    Reply {
        /// Bytes of this run's reply already durable, in the snapshot or journaled deltas.
        /// The reply only grows by appending, so the rest is exactly the unsaved suffix.
        persisted_bytes: usize,
    },
    /// A summary of earlier exchanges, kept in memory until it completes.
    Compaction {
        plan: Prepared,
        selection: ModelSelection,
        summary: String,
        /// The request budget the summary was planned for, which bounds its length.
        budget: usize,
        /// The batch to answer once the summary is saved; steering can widen it.
        after: Batch,
    },
}

impl ActiveRun {
    fn output(&self) -> &str {
        self.session
            .messages
            .iter()
            .rfind(|message| message.run_id == Some(self.run_id))
            .map_or("", |message| message.content.as_str())
    }

    fn compacting(&self) -> bool {
        matches!(self.work, Work::Compaction { .. })
    }

    fn run_mut(&mut self) -> &mut Run {
        let run_id = self.run_id;

        self.session
            .runs
            .iter_mut()
            .rfind(|run| run.id == run_id)
            .expect("an active reply has its run record")
    }
}

/// A title request in flight for one conversation.
struct Titling {
    /// Matches the result to this request, so a canceled one cannot answer a later one.
    request: RunId,
    /// Dropping the conversation aborts it.
    task: JoinHandle<()>,
    /// Explicit regenerations answered when it finishes.
    waiting: Vec<Reply<SessionSnapshot>>,
}

struct Worker {
    store: Store,
    backend: Arc<dyn Backend>,
    runtime: Handle,
    config: EngineConfig,
    commands: Sender<Command>,
    active: Option<ActiveRun>,
    subscribers: Vec<(Sender<EngineEvent>, Receiver<EngineEvent>)>,
    /// A queued input per conversation that is being edited. Runs stop short of it
    /// until it is released; this is never saved, so a restart releases it.
    held: HashMap<SessionId, MessageId>,
    /// The user's standing instructions, sent first in every reply. Never saved here.
    instructions: String,
    /// Models whose replies run fast. Never saved here.
    fast_models: Vec<ModelSelection>,
    /// The thinking effort chosen per model for replies. Never saved here.
    reasoning_efforts: Vec<ModelEffort>,
    /// At most one title request per conversation.
    titles: HashMap<SessionId, Titling>,
    /// Conversations whose latest state the store refused, written again before
    /// anything else changes them.
    unsaved: HashMap<SessionId, Unsaved>,
}

/// A snapshot that failed to commit, with the journal event that describes it.
struct Unsaved {
    session: SessionSnapshot,
    event: JournalEvent,
}

impl Worker {
    fn recover(&mut self) -> Result<(), ChatError> {
        for id in self.store.unfinished()? {
            let mut session = match self.store.load(id) {
                Ok(session) => session,
                Err(error @ (ChatError::Serialization(_) | ChatError::Inconsistent(_))) => {
                    tracing::warn!(
                        target: "halfstep::diagnostics",
                        parent: None,
                        %error,
                        "skipped an unreadable conversation during recovery"
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            let interrupted = session
                .runs
                .iter()
                .any(|run| run.status == RunStatus::Running);

            if session.paused && !interrupted && !session.compacting {
                continue;
            }

            session.paused |= !session.pending.is_empty();
            session.compacting = false;

            for run in &mut session.runs {
                if run.status == RunStatus::Running {
                    run.status = RunStatus::Interrupted;
                }
            }

            for message in &mut session.messages {
                if message.status == MessageStatus::Streaming {
                    message.status = MessageStatus::Interrupted;
                }
            }

            self.store.commit(
                &session,
                &JournalEvent::Recovered {
                    requires_resume: true,
                },
            )?;
        }

        Ok(())
    }

    /// Serves commands until shutdown or until every handle is dropped.
    ///
    /// Returns the shutdown reply unanswered, so the caller can close the store first.
    fn run(&mut self, receiver: Receiver<Command>) -> Option<(Reply<()>, Result<(), ChatError>)> {
        while let Ok(command) = receiver.recv_blocking() {
            match command {
                Command::Create(title, reply) => {
                    let session = SessionSnapshot::new(title, now_ms());
                    let result = self
                        .commit(&session, JournalEvent::Created)
                        .map(|()| session);
                    respond(reply, result);
                }
                Command::List(reply) => respond(reply, self.store.list()),
                Command::Load(id, reply) => respond(reply, self.load(id)),
                Command::Image(session, image, reply) => {
                    respond(reply, self.store.image(session, image))
                }
                Command::Submit {
                    id,
                    text,
                    mode,
                    selection,
                    images,
                    reply,
                } => {
                    let result = self.accept(id, text, mode, selection, images);
                    let batch = result.as_ref().ok().map(|accepted| match mode {
                        InputMode::Queue => Batch::Next,
                        InputMode::Steer => Batch::Through(accepted.message_id),
                    });
                    respond(reply, result);

                    if let Some(batch) = batch {
                        self.start_or_report(id, batch);
                    }
                }
                Command::Stop(id, reply) => {
                    let result = self.stop(id).and_then(|()| self.load(id));
                    respond(reply, result);
                }
                Command::Resume(id, selection, reply) => {
                    let result = self.resume(id, selection).and_then(|()| self.load(id));
                    respond(reply, result);
                }
                Command::Pin(id, source, text, reply) => respond(reply, self.pin(id, source, text)),
                Command::Unpin(id, source, reply) => respond(reply, self.unpin(id, source)),
                Command::SetChatContext(id, text, reply) => {
                    respond(reply, self.set_chat_context(id, text));
                }
                Command::RemoveQueued(id, message, reply) => {
                    respond(reply, self.remove_queued(id, message));
                }
                Command::EditPending(id, message, text, reply) => {
                    respond(reply, self.edit_pending(id, message, text));
                }
                Command::Hold(id, message, reply) => respond(reply, self.hold(id, message)),
                Command::Release(id, message, reply) => respond(reply, self.release(id, message)),
                Command::SteerNow(id, message, reply) => {
                    let result = self.steer_now(id, message).and_then(|()| self.load(id));
                    respond(reply, result);
                }
                Command::Delete(id, reply) => {
                    let result = self.store.delete(id);

                    if result.is_ok() {
                        self.held.remove(&id);
                        self.unsaved.remove(&id);

                        if let Some(titling) = self.titles.remove(&id) {
                            titling.task.abort();

                            for waiting in titling.waiting {
                                respond(waiting, Err(ChatError::NotFound(id)));
                            }
                        }

                        if self
                            .active
                            .as_ref()
                            .is_some_and(|active| active.session.id == id)
                            && let Some(active) = self.active.take()
                        {
                            active.task.abort();
                        }

                        self.publish(EngineEvent::SessionDeleted(id));
                    }

                    respond(reply, result);
                }
                Command::Export(id, reply) => {
                    match self.checkpoint().and_then(|()| self.save_unsaved(id)) {
                        Ok(()) => {
                            let exporter = self.store.exporter();
                            self.runtime
                                .spawn_blocking(move || respond(reply, exporter.export(id)));
                        }
                        Err(error) => respond(reply, Err(error)),
                    }
                }
                Command::Subscribe(reply) => {
                    let (sender, receiver) = async_channel::bounded(SUBSCRIBER_BACKLOG);
                    self.subscribers.push((sender, receiver.clone()));
                    respond(reply, Ok(receiver));
                }
                Command::Configure(settings, reply) => {
                    let result = within_instructions_limit(&settings.instructions).map(|()| {
                        self.config.compact_at_percent = settings.compact_at_percent;
                        self.config.web = settings.web;
                        self.instructions = settings.instructions;
                        self.fast_models = settings.fast_models;
                        self.reasoning_efforts = settings.reasoning_efforts;
                    });
                    respond(reply, result);
                }
                Command::RegenerateTitle(id, reply) => match self.load(id) {
                    Ok(session) => self.start_title(&session, Some(reply)),
                    Err(error) => respond(reply, Err(error)),
                },
                Command::Rename(id, title, reply) => respond(reply, self.rename(id, &title)),
                Command::Titled(id, request, result) => self.titled(id, request, result),
                Command::Shutdown(reply) => {
                    match self.stop_active().and_then(|()| self.save_all_unsaved()) {
                        Ok(()) => {
                            self.commands.close();

                            return Some((reply, Ok(())));
                        }
                        Err(error) => respond(reply, Err(error)),
                    }
                }
                Command::Close(reply) => {
                    let result = self.stop_active().and_then(|()| self.save_all_unsaved());
                    self.commands.close();

                    return Some((reply, result));
                }
                Command::Provider(run_id, update) => {
                    if let Err(error) = self.update(run_id, update) {
                        self.storage_failed(error);
                    }
                }
            }
        }

        if let Err(error) = self.stop_active().and_then(|()| self.save_all_unsaved()) {
            self.storage_failed(error);
        }

        None
    }

    /// Stops provider work owned by this worker and closes the database connection.
    fn close(self) -> Result<(), ChatError> {
        if let Some(active) = &self.active {
            active.task.abort();
        }

        for titling in self.titles.values() {
            titling.task.abort();
        }

        self.store.close()
    }

    fn load(&self, id: SessionId) -> Result<SessionSnapshot, ChatError> {
        if let Some(active) = self
            .active
            .as_ref()
            .filter(|active| active.session.id == id)
        {
            return Ok(active.session.clone());
        }

        if let Some(unsaved) = self.unsaved.get(&id) {
            return Ok(unsaved.session.clone());
        }

        self.store.load(id)
    }

    fn commit(&mut self, session: &SessionSnapshot, event: JournalEvent) -> Result<(), ChatError> {
        self.commit_with_images(session, event, &[], &[])
    }

    fn commit_with_images(
        &mut self,
        session: &SessionSnapshot,
        event: JournalEvent,
        descriptors: &[ImageAttachment],
        images: &[ImageInput],
    ) -> Result<(), ChatError> {
        self.save_unsaved(session.id)?;
        self.store
            .commit_with_images(session, &event, descriptors, images)?;
        self.committed(session, &event);

        Ok(())
    }

    /// Brings an active run and subscribers up to a snapshot just committed.
    fn committed(&mut self, session: &SessionSnapshot, event: &JournalEvent) {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.session.id == session.id)
        {
            active.session = session.clone();
            let output_bytes = active.output().len();

            if let Work::Reply { persisted_bytes } = &mut active.work {
                *persisted_bytes = output_bytes;
            }
        }

        self.publish_change(session, event);
    }

    fn publish_change(&mut self, session: &SessionSnapshot, event: &JournalEvent) {
        self.publish(EngineEvent::SessionChanged(session.clone()));

        let status = match event {
            JournalEvent::RunStarted { .. } | JournalEvent::CompactionStarted { .. } => {
                RunStatus::Running
            }
            JournalEvent::StartFailed { .. } if self.active.is_some() => return,
            JournalEvent::StartFailed { .. }
            | JournalEvent::ContextBlocked { .. }
            | JournalEvent::CompactionFailed { .. } => RunStatus::Failed,
            JournalEvent::CompactionStopped => RunStatus::Stopped,
            JournalEvent::Compacted { .. }
            | JournalEvent::RunFinished {
                status: RunStatus::Complete,
                ..
            } if !session.pending.is_empty() => {
                if session.paused {
                    RunStatus::Interrupted
                } else if self.held.get(&session.id) == Some(&session.pending[0].message_id) {
                    RunStatus::Stopped
                } else {
                    return;
                }
            }
            JournalEvent::RunFinished { status, .. } => *status,
            _ => return,
        };
        self.publish(EngineEvent::ReplyStatus {
            session: session.id,
            status,
        });
    }

    /// Commits a run's final state, or keeps it in memory when the store refuses it.
    ///
    /// The run is already over, so nothing else holds its reply. A kept state pauses
    /// any remaining queue, as recovery does, so only an explicit Resume continues.
    fn commit_or_keep(
        &mut self,
        mut session: SessionSnapshot,
        event: JournalEvent,
    ) -> Result<(), ChatError> {
        let Err(error) = self.commit(&session, event.clone()) else {
            return Ok(());
        };

        session.paused |= !session.pending.is_empty();
        self.publish_change(&session, &event);
        self.unsaved.insert(session.id, Unsaved { session, event });

        Err(error)
    }

    /// Writes a state the store refused earlier, if this conversation has one.
    fn save_unsaved(&mut self, id: SessionId) -> Result<(), ChatError> {
        let Some(unsaved) = self.unsaved.get(&id) else {
            return Ok(());
        };

        self.store.commit(&unsaved.session, &unsaved.event)?;
        self.unsaved.remove(&id);

        Ok(())
    }

    fn save_all_unsaved(&mut self) -> Result<(), ChatError> {
        let ids: Vec<SessionId> = self.unsaved.keys().copied().collect();

        for id in ids {
            self.save_unsaved(id)?;
        }

        Ok(())
    }

    fn accept(
        &mut self,
        id: SessionId,
        text: String,
        mode: InputMode,
        selection: ModelSelection,
        images: Vec<ImageInput>,
    ) -> Result<AcceptedInput, ChatError> {
        if text.trim().is_empty() && images.is_empty() {
            return Err(ChatError::EmptyInput);
        }

        if selection.model.trim().is_empty() {
            return Err(ChatError::EmptyModel);
        }

        let descriptors = crate::images::validate(&images)?;
        let mut session = self.load(id)?;

        let joins = mode == InputMode::Steer || (session.paused && has_unfinished_turn(&session));

        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session.id != id)
        {
            self.stop_active()?;
        }

        let message = Message {
            id: MessageId::new(),
            role: Role::User,
            content: text,
            status: MessageStatus::Complete,
            created_at_ms: now_ms(),
            run_id: None,
            images: descriptors.clone(),
        };
        let pending = PendingInput {
            message_id: message.id,
            selection: selection.clone(),
        };
        let mut title = None;

        let mut answering = None;

        if mode == InputMode::Steer {
            match self
                .active
                .as_mut()
                .filter(|active| active.session.id == id)
            {
                Some(ActiveRun {
                    work: Work::Compaction { after, .. },
                    ..
                }) => {
                    answering = Some(batch_len(&session, after));
                    *after = Batch::Through(message.id);
                }
                Some(_) => {
                    self.finish(Ending::Stopped)?;
                    session = self.load(id)?;
                }
                None => {}
            }
        }

        session.paused = false;
        session.pending.push(pending);

        let accepted = AcceptedInput {
            session_id: id,
            message_id: message.id,
        };

        if session.messages.is_empty()
            && !session.title_edited
            && (session.title.trim().is_empty() || session.title == DEFAULT_TITLE)
        {
            session.title = conversation_title(&message.content);
            title = Some(session.title.clone());
        }

        session.updated_at_ms = message.created_at_ms;
        session.last_error = None;
        session.last_failure = None;
        session.messages.push(message.clone());
        if joins {
            steer_first(&mut session, message.id, answering);
            steer_through(&mut session, message.id);
        }
        let event = JournalEvent::Accepted {
            message: message.clone(),
            mode,
            selection,
            title,
        };
        self.commit_with_images(&session, event, &descriptors, &images)?;

        Ok(accepted)
    }

    fn stop(&mut self, id: SessionId) -> Result<(), ChatError> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session.id == id)
        {
            return self.finish(Ending::Stopped);
        }

        let mut session = self.load(id)?;

        if session.paused || session.pending.is_empty() {
            return Ok(());
        }

        session.paused = true;
        self.commit(&session, JournalEvent::Paused)
    }

    fn stop_active(&mut self) -> Result<(), ChatError> {
        if self.active.is_some() {
            self.finish(Ending::Stopped)?;
        }

        Ok(())
    }

    fn resume(
        &mut self,
        id: SessionId,
        selection: Option<ModelSelection>,
    ) -> Result<(), ChatError> {
        if selection
            .as_ref()
            .is_some_and(|selection| selection.model.trim().is_empty())
        {
            return Err(ChatError::EmptyModel);
        }

        let mut session = self.load(id)?;

        if session.pending.is_empty() {
            return Ok(());
        }

        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session.id != id || selection.is_some())
        {
            self.stop_active()?;
            session = self.load(id)?;
        }

        let event = JournalEvent::Resumed {
            selection_override: selection.clone(),
        };

        if let Some(selection) = selection {
            let batch = next_batch(&session);

            for pending in &mut session.pending {
                if batch.contains(&pending.message_id) {
                    pending.selection.clone_from(&selection);
                }
            }
        }

        session.paused = false;
        session.last_error = None;
        session.last_failure = None;
        self.commit(&session, event)?;
        self.start(id, Batch::Next)
    }

    fn steer_now(&mut self, id: SessionId, target: MessageId) -> Result<(), ChatError> {
        let session = self.load(id)?;

        if !session.is_pending(target) {
            return Err(ChatError::NotQueued);
        }

        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session.id != id)
        {
            self.stop_active()?;
        }

        let mut answering = None;

        if let Some(active) = self.active.as_mut() {
            if let Work::Compaction { after, .. } = &mut active.work {
                answering = Some(batch_len(&session, after));
                *after = Batch::Through(target);
            } else {
                let answering = active
                    .session
                    .runs
                    .last()
                    .is_some_and(|run| run.inputs().contains(&target));

                if answering {
                    return Ok(());
                }

                self.finish(Ending::Stopped)?;
            }
        }

        let mut session = self.load(id)?;
        steer_first(&mut session, target, answering);
        steer_through(&mut session, target);
        session.paused = false;
        session.last_error = None;
        session.last_failure = None;
        session.updated_at_ms = now_ms();
        self.commit(&session, JournalEvent::Steered { message_id: target })?;
        self.start(id, Batch::Through(target))
    }

    fn remove_queued(
        &mut self,
        id: SessionId,
        target: MessageId,
    ) -> Result<SessionSnapshot, ChatError> {
        let mut session = self.load(id)?;
        let Some(index) = session
            .pending
            .iter()
            .position(|pending| pending.message_id == target)
            .filter(|_| !session.is_started(target))
        else {
            return Err(ChatError::NotQueued);
        };

        let Some(position) = session
            .messages
            .iter()
            .position(|message| message.id == target)
        else {
            return Err(ChatError::Inconsistent("a queued input has no message"));
        };

        session.pending.remove(index);
        let message = session.messages.remove(position);
        session
            .working_state
            .retain(|record| record.source_message_id != target);
        if session.steered_through == Some(target) {
            session.steered_through = None;
        }
        let summary_unneeded = session.pending.is_empty()
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.session.id == id && active.compacting());
        if summary_unneeded {
            session.compacting = false;
        }
        if session.pending.is_empty() {
            session.paused = false;
            session.last_error = None;
            session.last_failure = None;
        }
        let retitled = titled_from(&session, &message);
        let event = JournalEvent::Dequeued {
            message_id: target,
            retitled,
        };
        if retitled {
            session.title = session
                .messages
                .iter()
                .find(|message| message.role == Role::User)
                .map_or_else(
                    || DEFAULT_TITLE.to_owned(),
                    |next| conversation_title(&next.content),
                );
        }
        session.updated_at_ms = now_ms();
        self.save_unsaved(id)?;
        self.store.withdraw(&session, &event, &message)?;
        if summary_unneeded && let Some(active) = self.active.take() {
            active.task.abort();
            self.publish(EngineEvent::ReplyStatus {
                session: id,
                status: RunStatus::Stopped,
            });
        }
        self.committed(&session, &event);
        self.release(id, target)?;

        self.load(id)
    }

    fn hold(&mut self, id: SessionId, target: MessageId) -> Result<(), ChatError> {
        let session = self.load(id)?;

        if session.is_started(target) {
            return Err(ChatError::AlreadySent);
        }

        if !session.is_pending(target) {
            return Err(ChatError::NotQueued);
        }

        let replaced = self.held.insert(id, target);

        if replaced.is_some_and(|replaced| replaced != target) {
            self.start(id, Batch::Next)?;
        }

        Ok(())
    }

    /// Ends the hold on `target`, if it is the held input, and resumes dispatch.
    fn release(&mut self, id: SessionId, target: MessageId) -> Result<(), ChatError> {
        if self.held.get(&id) == Some(&target) {
            self.held.remove(&id);
            self.start(id, Batch::Next)?;
        }

        Ok(())
    }

    fn edit_pending(
        &mut self,
        id: SessionId,
        target: MessageId,
        text: String,
    ) -> Result<SessionSnapshot, ChatError> {
        let mut session = self.load(id)?;

        if session.is_started(target) {
            if self.held.get(&id) == Some(&target) {
                self.held.remove(&id);
            }

            return Err(ChatError::AlreadySent);
        }

        if !session.is_pending(target) {
            return Err(ChatError::NotQueued);
        }

        let index = session
            .messages
            .iter()
            .position(|message| message.id == target)
            .ok_or(ChatError::Inconsistent("a queued input has no message"))?;
        let message = &session.messages[index];

        if text.trim().is_empty() && message.images.is_empty() {
            return Err(ChatError::EmptyInput);
        }

        if message.content != text {
            let retitled = titled_from(&session, message).then(|| conversation_title(&text));

            if let Some(title) = &retitled {
                session.title.clone_from(title);
            }

            session.messages[index].content.clone_from(&text);
            session.updated_at_ms = now_ms();
            self.commit(
                &session,
                JournalEvent::Edited {
                    message_id: target,
                    content: text,
                    title: retitled,
                },
            )?;
        }

        self.release(id, target)?;

        self.load(id)
    }

    fn pin(
        &mut self,
        id: SessionId,
        source: MessageId,
        text: String,
    ) -> Result<SessionSnapshot, ChatError> {
        if text.trim().is_empty() {
            return Err(ChatError::EmptyInput);
        }

        let mut session = self.load(id)?;

        if !session.messages.iter().any(|message| message.id == source) {
            return Err(ChatError::InvalidSource);
        }

        let record = WorkingState {
            kind: WorkingStateKind::Pin,
            source_message_id: source,
            content: text,
        };
        let mut has_pin = false;
        let mut changed = false;
        session.working_state.retain_mut(|existing| {
            if existing.kind != WorkingStateKind::Pin || existing.source_message_id != source {
                return true;
            }

            if has_pin {
                changed = true;

                return false;
            }

            has_pin = true;
            if existing.content != record.content {
                existing.content.clone_from(&record.content);
                changed = true;
            }

            true
        });

        if !has_pin {
            session.working_state.push(record.clone());
            changed = true;
        }

        if changed {
            self.commit(&session, JournalEvent::Pinned { record })?;
        }

        Ok(session)
    }

    fn unpin(&mut self, id: SessionId, source: MessageId) -> Result<SessionSnapshot, ChatError> {
        let mut session = self.load(id)?;
        let previous_count = session.working_state.len();
        session.working_state.retain(|record| {
            record.kind != WorkingStateKind::Pin || record.source_message_id != source
        });

        if session.working_state.len() != previous_count {
            self.commit(
                &session,
                JournalEvent::Unpinned {
                    source_message_id: source,
                },
            )?;
        }

        Ok(session)
    }

    fn set_chat_context(
        &mut self,
        id: SessionId,
        text: Option<String>,
    ) -> Result<SessionSnapshot, ChatError> {
        let text = text
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());

        if let Some(text) = &text {
            within_instructions_limit(text)?;
        }

        let mut session = self.load(id)?;

        if session.chat_context != text {
            session.chat_context = text;
            self.commit(
                &session,
                JournalEvent::ChatContextSet {
                    chat_context: session.chat_context.clone(),
                },
            )?;
        }

        Ok(session)
    }

    /// How fast replies from `selection` run: fast when the user turned it on for
    /// that model and account.
    fn speed(&self, selection: &ModelSelection) -> Speed {
        let fast = self
            .fast_models
            .iter()
            .any(|model| model.same_target(selection));

        if fast { Speed::Fast } else { Speed::Standard }
    }

    /// The thinking effort replies from `selection` ask for, or `None` for the
    /// provider's default.
    fn effort(&self, selection: &ModelSelection) -> Option<ReasoningEffort> {
        self.reasoning_efforts
            .iter()
            .find(|chosen| chosen.model.same_target(selection))
            .map(|chosen| chosen.effort)
    }

    /// The context bytes a request for `selection` may use before summarizing.
    fn context_budget(&self, selection: &ModelSelection) -> usize {
        let window = self
            .backend
            .context_window(selection)
            .unwrap_or(DEFAULT_CONTEXT_TOKENS);
        let budget = context_budget_bytes(window, self.config.compact_at_percent);

        self.config
            .context_budget_bytes
            .map_or(budget, |cap| cap.min(budget))
    }

    fn start_or_report(&mut self, id: SessionId, batch: Batch) {
        if let Err(error) = self.start(id, batch) {
            self.storage_failed(error);
        }
    }

    /// Starts the next run, or pauses with the failure when it cannot start, so the
    /// queue waits for Resume instead of idling with nothing running.
    fn start(&mut self, id: SessionId, batch: Batch) -> Result<(), ChatError> {
        let result = self.try_start(id, batch);

        if let Err(error) = &result {
            self.start_failed(id, error);
        }

        result
    }

    fn start_failed(&mut self, id: SessionId, error: &ChatError) {
        let Ok(mut session) = self.load(id) else {
            return;
        };

        if session.pending.is_empty() {
            return;
        }

        let failure = Failure::local(FailureKind::Interrupted);
        failure.emit_diagnostic();
        let message = format!("The reply could not start ({error}). Resume to try again.");
        session.paused = true;
        session.last_error = Some(message.clone());
        session.last_failure = Some(failure);
        session.updated_at_ms = now_ms();
        let _ = self.commit_or_keep(
            session,
            JournalEvent::StartFailed {
                error: message,
                failure,
            },
        );
    }

    fn try_start(&mut self, id: SessionId, batch: Batch) -> Result<(), ChatError> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session.id == id)
        {
            return Ok(());
        }

        let mut session = self.load(id)?;

        if session.paused || session.pending.is_empty() {
            return Ok(());
        }

        let inputs = match batch {
            Batch::Through(target) => session
                .pending
                .iter()
                .position(|pending| pending.message_id == target)
                .map_or_else(
                    || next_batch(&session),
                    |end| {
                        session.pending[..=end]
                            .iter()
                            .map(|pending| pending.message_id)
                            .collect()
                    },
                ),
            Batch::Next => next_batch(&session),
        };
        let inputs = held_back(inputs, self.held.get(&id));

        if inputs.is_empty() {
            return Ok(());
        }

        if self.active.is_some() {
            session.paused = true;

            return self.commit(&session, JournalEvent::Paused);
        }

        let attachments = context::attachment_bytes(&session, &inputs);

        if attachments > MAX_CONTEXT_IMAGE_BYTES {
            return self.block(
                session,
                &ChatError::AttachmentsTooLarge {
                    bytes: attachments,
                    maximum: MAX_CONTEXT_IMAGE_BYTES,
                },
            );
        }

        let budget = self.context_budget(&session.pending[0].selection);
        let load = context::input_load(&session, &inputs);

        if load > budget {
            return self.block(
                session,
                &ChatError::InputTooLarge {
                    bytes: load,
                    budget,
                },
            );
        }

        let plan = context::plan(&session, &inputs, &self.instructions);

        if let Some(prepared) = plan.compaction(budget) {
            return self.start_compaction(session, prepared, budget, batch);
        }

        let (messages, manifest) = match plan.materialize(&self.store, &session, budget) {
            Ok(context) => context,
            Err(error @ (ChatError::ContextLimit { .. } | ChatError::ImageContextLimit { .. })) => {
                return self.block(session, &error);
            }
            Err(error) => return Err(error),
        };
        let pending = &session.pending[0];
        let run_id = RunId::new();
        let assistant_id = MessageId::new();
        let selection = pending.selection.clone();
        let credential_id = self.backend.credential_id(selection.provider);
        let request = ChatRequest {
            session_id: id,
            run_id,
            selection: selection.clone(),
            credential_id,
            messages,
            purpose: RequestPurpose::Reply,
            web: self.config.web,
            speed: self.speed(&selection),
            effort: self.effort(&selection),
        };
        let run = Run {
            id: run_id,
            input_id: *inputs
                .last()
                .expect("a batch holds at least the first pending input"),
            input_ids: inputs,
            assistant_id,
            selection,
            credential_id,
            status: RunStatus::Running,
            error: None,
            failure: None,
            context: manifest,
            sources: Vec::new(),
            web_activity: None,
        };
        place_new_inputs(&mut session, run.inputs());
        if session
            .steered_through
            .is_some_and(|target| run.inputs().contains(&target))
        {
            session.steered_through = None;
        }
        session.messages.push(Message {
            id: assistant_id,
            role: Role::Assistant,
            content: String::new(),
            status: MessageStatus::Streaming,
            created_at_ms: now_ms(),
            run_id: Some(run_id),
            images: Vec::new(),
        });
        session.runs.push(run.clone());
        self.commit(&session, JournalEvent::RunStarted { run })?;
        let backend = self.backend.clone();
        let commands = self.commands.clone();
        let task = self.runtime.spawn(stream(backend, request, commands));
        self.active = Some(ActiveRun {
            session,
            run_id,
            task,
            work: Work::Reply { persisted_bytes: 0 },
        });

        Ok(())
    }

    /// Pauses a queue whose next request cannot fit, keeping its inputs queued.
    fn block(&mut self, mut session: SessionSnapshot, error: &ChatError) -> Result<(), ChatError> {
        let failure = Failure::local(FailureKind::ContextLimit);
        failure.emit_diagnostic();
        session.paused = true;
        session.last_error = Some(error.to_string());
        session.last_failure = Some(failure);

        self.commit(
            &session,
            JournalEvent::ContextBlocked {
                error: error.to_string(),
                failure,
            },
        )
    }

    /// Writes a summary of the oldest exchanges before answering `after`.
    ///
    /// The request goes to the connection and model of the input being answered.
    fn start_compaction(
        &mut self,
        mut session: SessionSnapshot,
        mut plan: Prepared,
        budget: usize,
        after: Batch,
    ) -> Result<(), ChatError> {
        let run_id = RunId::new();
        let selection = session.pending[0].selection.clone();
        let request = ChatRequest {
            session_id: session.id,
            run_id,
            credential_id: self.backend.credential_id(selection.provider),
            selection: selection.clone(),
            messages: std::mem::take(&mut plan.messages),
            purpose: RequestPurpose::Summary,
            web: WebAccess::Off,
            speed: Speed::Standard,
            effort: None,
        };
        session.compacting = true;
        self.commit(
            &session,
            JournalEvent::CompactionStarted {
                through_run: plan.through_run,
                source_bytes: plan.source_bytes,
            },
        )?;
        let task = self
            .runtime
            .spawn(stream(self.backend.clone(), request, self.commands.clone()));
        self.active = Some(ActiveRun {
            session,
            run_id,
            task,
            work: Work::Compaction {
                plan,
                selection,
                summary: String::new(),
                budget,
                after,
            },
        });

        Ok(())
    }

    /// Saves a finished summary, or pauses with the failure, then continues if it can.
    fn finish_compaction(&mut self, error: Option<BackendError>) -> Result<(), ChatError> {
        let Some(active) = self.active.take() else {
            return Ok(());
        };
        let Work::Compaction {
            plan,
            selection,
            summary,
            budget,
            after,
        } = active.work
        else {
            self.active = Some(active);

            return Ok(());
        };
        active.task.abort();
        let mut session = active.session;
        session.compacting = false;
        session.updated_at_ms = now_ms();
        let error = error.or_else(|| {
            summary.trim().is_empty().then(|| {
                BackendError::new(
                    FailureKind::IncompleteResponse,
                    "The model returned an empty summary.",
                )
                .during(Operation::Inference)
            })
        });

        if let Some(error) = error {
            let failure = error.failure();
            failure.emit_diagnostic();
            let message = format!(
                "Halfstep could not summarize earlier messages to make room in the context. {} Resume to try again; your history is unchanged.",
                error.message()
            );
            session.paused = true;
            session.last_error = Some(message.clone());
            session.last_failure = Some(failure);

            return self.commit_or_keep(
                session,
                JournalEvent::CompactionFailed {
                    error: message,
                    failure,
                },
            );
        }

        let record = Compaction {
            through_run: plan.through_run,
            message_ids: plan.message_ids,
            summary: compaction::bounded_summary(summary, budget),
            selection,
            created_at_ms: session.updated_at_ms,
            source_bytes: plan.source_bytes,
        };
        session.compactions.push(record.clone());
        let event = JournalEvent::Compacted { compaction: record };
        let id = session.id;
        self.commit_or_keep(session, event)?;

        self.start(id, after)
    }

    /// Cancels a summary in progress and pauses, as stopping a reply does.
    fn stop_compaction(&mut self) -> Result<(), ChatError> {
        let Some(active) = self.active.take() else {
            return Ok(());
        };
        active.task.abort();
        let mut session = active.session;
        session.compacting = false;
        session.paused = true;
        session.updated_at_ms = now_ms();

        self.commit_or_keep(session, JournalEvent::CompactionStopped)
    }

    fn update(&mut self, run_id: RunId, update: ProviderUpdate) -> Result<(), ChatError> {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.run_id == run_id)
        else {
            return Ok(());
        };

        if let Work::Compaction {
            summary, budget, ..
        } = &mut active.work
        {
            return match update {
                ProviderUpdate::Delta(delta) => {
                    let limit = compaction::summary_limit(*budget);
                    summary.push_str(&delta);
                    if summary.len() > limit {
                        return self.finish_compaction(None);
                    }

                    Ok(())
                }
                ProviderUpdate::Web(_) | ProviderUpdate::Cited(_) | ProviderUpdate::Checkpoint => {
                    Ok(())
                }
                ProviderUpdate::Complete => self.finish_compaction(None),
                ProviderUpdate::Failed(error) => self.finish_compaction(Some(error)),
            };
        }

        match update {
            ProviderUpdate::Delta(delta) => {
                let message = active
                    .session
                    .messages
                    .iter_mut()
                    .rfind(|message| message.run_id == Some(run_id))
                    .expect("a running session has its assistant message");

                if message.content.len().saturating_add(delta.len())
                    > self.config.response_limit_bytes
                {
                    let limit = self.config.response_limit_bytes;

                    return self.finish(Ending::Failed(BackendError::new(
                        FailureKind::ResponseLimit,
                        format!("The response exceeded the {limit} byte limit."),
                    )));
                }

                let from = message.content.len();
                message.content.push_str(&delta);
                active.run_mut().web_activity = None;
                let session = active.session.id;
                self.publish(EngineEvent::ReplyStreamed {
                    session,
                    run: run_id,
                    from,
                    text: delta,
                });
            }
            ProviderUpdate::Web(activity) => {
                active.run_mut().web_activity = Some(activity);
                let snapshot = active.session.clone();
                self.publish(EngineEvent::SessionChanged(snapshot));
            }
            ProviderUpdate::Cited(source) => {
                let run = active.run_mut();

                if !run.sources.iter().any(|known| known.url == source.url) {
                    run.sources.push(source);
                    let snapshot = active.session.clone();
                    self.publish(EngineEvent::SessionChanged(snapshot));
                }
            }
            ProviderUpdate::Checkpoint => self.checkpoint()?,
            ProviderUpdate::Complete => {
                let id = active.session.id;
                self.finish(Ending::Complete)?;
                self.title_first_reply(id);
                self.start(id, Batch::Next)?;
            }
            ProviderUpdate::Failed(error) => self.finish(Ending::Failed(error))?,
        }

        Ok(())
    }

    fn checkpoint(&mut self) -> Result<(), ChatError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let Work::Reply { persisted_bytes } = active.work else {
            return Ok(());
        };
        let output = active.output();
        let output_bytes = output.len();
        let unsaved = &output[persisted_bytes..];

        if unsaved.is_empty() {
            return Ok(());
        }

        self.store
            .append_output(active.session.id, active.run_id, unsaved)?;
        active.work = Work::Reply {
            persisted_bytes: output_bytes,
        };

        Ok(())
    }

    fn finish(&mut self, ending: Ending) -> Result<(), ChatError> {
        if self.active.as_ref().is_some_and(ActiveRun::compacting) {
            return self.stop_compaction();
        }

        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        active.task.abort();
        let status = ending.status();
        let error = match ending {
            Ending::Failed(error) => Some(error),
            Ending::Complete | Ending::Stopped | Ending::Interrupted => None,
        };
        let message = active
            .session
            .messages
            .iter_mut()
            .rfind(|message| message.run_id == Some(active.run_id))
            .expect("an active generation has its assistant message");
        let failure = error.as_ref().map(BackendError::failure);
        if let Some(failure) = failure {
            failure.emit_diagnostic();
        }

        let error = error.map(|error| presentable(&error, &message.content));
        message.status = match status {
            RunStatus::Complete => MessageStatus::Complete,
            RunStatus::Failed => MessageStatus::Failed,
            _ => MessageStatus::Interrupted,
        };

        let message = message.clone();
        let run = active.run_mut();
        run.status = status;
        run.web_activity = None;
        run.error.clone_from(&error);
        run.failure = failure;
        let inputs = run.inputs().to_vec();

        if status == RunStatus::Complete {
            active
                .session
                .pending
                .retain(|input| !inputs.contains(&input.message_id));
        } else {
            active.session.paused = true;
        }

        active.session.last_error.clone_from(&error);
        active.session.last_failure = failure;
        active.session.updated_at_ms = now_ms();
        self.commit_or_keep(
            active.session,
            JournalEvent::RunFinished {
                run_id: active.run_id,
                status,
                error,
                failure,
                message,
            },
        )
    }

    /// Asks for a model-written title once the conversation's first reply finishes.
    ///
    /// A title is a nicety, so a conversation that cannot be loaded just keeps its own.
    fn title_first_reply(&mut self, id: SessionId) {
        let Ok(session) = self.load(id) else {
            return;
        };
        let finished = session
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Complete)
            .count();

        if finished == 1 && !session.title_edited {
            self.start_title(&session, None);
        }
    }

    /// Starts a title request for `session`, or has `waiting` join the one running.
    ///
    /// The model comes from the latest reply's connection, else the first queued
    /// input's. Without one, or before anything was sent, `waiting` gets an error.
    fn start_title(&mut self, session: &SessionSnapshot, waiting: Option<Reply<SessionSnapshot>>) {
        if let Some(titling) = self.titles.get_mut(&session.id) {
            titling.waiting.extend(waiting);

            return;
        }

        let latest_reply = session.runs.last();
        let chat = latest_reply
            .map(|run| &run.selection)
            .or_else(|| session.pending.first().map(|pending| &pending.selection));
        let request = match chat.and_then(|chat| self.backend.title_model(chat)) {
            Some(model) => {
                let credential_id = if waiting.is_some() {
                    self.backend.credential_id(model.provider)
                } else {
                    latest_reply.and_then(|run| run.credential_id)
                };

                title::title_request(session, model, credential_id)
                    .ok_or("Send a message before regenerating the title.")
            }
            None => Err("This connection cannot write titles."),
        };
        let request = match request {
            Ok(request) => request,
            Err(message) => {
                if let Some(reply) = waiting {
                    respond(reply, Err(untitled(message)));
                }

                return;
            }
        };

        let id = session.id;
        let request_id = request.run_id;
        let backend = self.backend.clone();
        let commands = self.commands.clone();
        let task = self.runtime.spawn(async move {
            let result = match backend.stream(request).await {
                Ok(stream) => title::read_title(stream).await,
                Err(error) => Err(error),
            };
            let _ = commands.send(Command::Titled(id, request_id, result)).await;
        });

        self.titles.insert(
            id,
            Titling {
                request: request_id,
                task,
                waiting: waiting.into_iter().collect(),
            },
        );
    }

    /// Saves a finished title request's title and answers everyone waiting for it.
    ///
    /// A failure keeps the current title; only an explicit regeneration reports it.
    fn titled(
        &mut self,
        id: SessionId,
        request: RunId,
        result: Result<Option<String>, BackendError>,
    ) {
        if self
            .titles
            .get(&id)
            .is_none_or(|titling| titling.request != request)
        {
            return;
        }

        let Some(titling) = self.titles.remove(&id) else {
            return;
        };

        let result = match result {
            Ok(Some(title)) => self.set_title(id, title, false),
            Ok(None) => Err(untitled("No title came back. Try again.")),
            Err(error) => Err(ChatError::TitleFailed(error.into())),
        };

        for reply in titling.waiting {
            respond(reply, result.clone());
        }
    }

    /// Names the conversation as the user wrote it and cancels any title request.
    fn rename(&mut self, id: SessionId, title: &str) -> Result<SessionSnapshot, ChatError> {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");

        if title.is_empty() {
            return Err(ChatError::EmptyTitle);
        }

        let title = title.chars().take(crate::MAX_TITLE_CHARS).collect();
        let session = self.set_title(id, title, true)?;

        if let Some(titling) = self.titles.remove(&id) {
            titling.task.abort();

            for waiting in titling.waiting {
                respond(waiting, Ok(session.clone()));
            }
        }

        Ok(session)
    }

    /// Retitles a conversation without moving it in the picker. `edited` records
    /// whether the user wrote the title.
    fn set_title(
        &mut self,
        id: SessionId,
        title: String,
        edited: bool,
    ) -> Result<SessionSnapshot, ChatError> {
        let mut session = self.load(id)?;

        if session.title != title || session.title_edited != edited {
            session.title = title;
            session.title_edited = edited;
            self.commit(
                &session,
                JournalEvent::TitleSet {
                    title: session.title.clone(),
                    edited,
                },
            )?;
        }

        Ok(session)
    }

    /// Stops a run whose output can no longer be saved, keeping its reply in memory.
    ///
    /// Other errors, such as an image missing from a run that could not start, are
    /// already shown as the conversation's failure.
    fn storage_failed(&mut self, error: ChatError) {
        let _ = self.finish(Ending::Interrupted);

        if matches!(
            error,
            ChatError::Storage(_) | ChatError::Io(_) | ChatError::Serialization(_)
        ) {
            self.publish(EngineEvent::StorageFailed(error));
        }
    }

    /// Coalesces unread snapshots per conversation and reply status across the engine.
    fn publish(&mut self, event: EngineEvent) {
        self.subscribers
            .retain(|(sender, receiver)| !sender.is_closed() && receiver.receiver_count() > 1);
        let mut remaining = self.subscribers.len();
        let mut pending = Some(event);

        self.subscribers.retain(|(sender, receiver)| {
            remaining -= 1;
            let event = if remaining == 0 {
                pending.take().expect("last subscriber takes event")
            } else {
                pending
                    .as_ref()
                    .expect("event remains for subscribers")
                    .clone()
            };

            let mut unread: Vec<EngineEvent> = std::iter::from_fn(|| receiver.try_recv().ok())
                .filter_map(|older| coalesce(older, &event))
                .collect();

            if !absorbs(&mut unread, &event) {
                unread.push(event);
            }

            if unread.len() > UPDATE_BACKLOG {
                let status = unread
                    .iter()
                    .position(|event| matches!(event, EngineEvent::ReplyStatus { .. }));
                let updates = unread.len() - usize::from(status.is_some());

                if updates > UPDATE_BACKLOG {
                    let oldest = if status == Some(0) { 1 } else { 0 };
                    unread.remove(oldest);
                }
            }

            unread
                .into_iter()
                .all(|event| sender.try_send(event).is_ok())
        });
    }
}

const UPDATE_BACKLOG: usize = 64;
/// Reserve one additional slot for the latest reply transition.
const SUBSCRIBER_BACKLOG: usize = UPDATE_BACKLOG + 1;

/// A deleted reply may have already superseded the previous conversation's stop.
/// Keep the stop, not the deleted reply's unread start or outcome.
fn coalesce(older: EngineEvent, newer: &EngineEvent) -> Option<EngineEvent> {
    let session = match &older {
        EngineEvent::SessionChanged(snapshot) => snapshot.id,
        EngineEvent::ReplyStreamed { session, .. } => *session,
        EngineEvent::ReplyStatus { session, .. } => {
            return match newer {
                EngineEvent::ReplyStatus { .. } => None,
                EngineEvent::SessionDeleted(id) if id == session => {
                    Some(EngineEvent::ReplyStatus {
                        session: *id,
                        status: RunStatus::Stopped,
                    })
                }
                _ => Some(older),
            };
        }
        EngineEvent::SessionDeleted(_) | EngineEvent::StorageFailed(_) => return Some(older),
    };

    match newer {
        EngineEvent::SessionChanged(snapshot) if snapshot.id == session => None,
        EngineEvent::SessionDeleted(id) if *id == session => None,
        _ => Some(older),
    }
}

/// Folds streamed text into the unread event for the same conversation, so a
/// subscriber that falls behind still has at most one content update per conversation.
/// Returns whether `event` was absorbed.
fn absorbs(unread: &mut [EngineEvent], event: &EngineEvent) -> bool {
    let EngineEvent::ReplyStreamed {
        session,
        run,
        from,
        text,
    } = event
    else {
        return false;
    };

    for older in unread.iter_mut().rev() {
        match older {
            EngineEvent::SessionChanged(snapshot) if snapshot.id == *session => {
                return snapshot.append_streamed(*run, *from, text);
            }
            EngineEvent::ReplyStreamed {
                session: earlier,
                run: earlier_run,
                from: earlier_from,
                text: earlier_text,
            } if earlier == session => {
                let continues = earlier_run == run && *earlier_from + earlier_text.len() == *from;

                if continues {
                    earlier_text.push_str(text);
                }

                return continues;
            }
            _ => {}
        }
    }

    false
}

async fn stream(backend: Arc<dyn Backend>, request: ChatRequest, commands: Sender<Command>) {
    let run_id = request.run_id;
    let result = backend.stream(request).await;
    let mut output = match result {
        Ok(output) => output,
        Err(error) => {
            let _ = commands
                .send(Command::Provider(run_id, ProviderUpdate::Failed(error)))
                .await;

            return;
        }
    };
    let mut timer = tokio::time::interval(CHECKPOINT_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut batch = tokio::time::interval(STREAM_BATCH_INTERVAL);
    batch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut text = String::new();
    let mut uncheckpointed = false;

    loop {
        let update = tokio::select! {
            _ = timer.tick(), if uncheckpointed || !text.is_empty() => {
                uncheckpointed = false;
                Some(ProviderUpdate::Checkpoint)
            }
            _ = batch.tick(), if !text.is_empty() => None,
            event = output.next() => Some(match event {
                Some(Ok(StreamEvent::TextDelta(delta))) => {
                    text.push_str(&delta);
                    uncheckpointed = true;

                    continue;
                }
                Some(Ok(StreamEvent::Web(activity))) => ProviderUpdate::Web(activity),
                Some(Ok(StreamEvent::Cited(source))) => ProviderUpdate::Cited(source),
                Some(Ok(StreamEvent::Completed { .. })) => ProviderUpdate::Complete,
                Some(Err(error)) => ProviderUpdate::Failed(error),
                None => ProviderUpdate::Failed(BackendError::new(
                    FailureKind::IncompleteResponse,
                    "The provider stream ended without a completion event.",
                ).during(Operation::Inference)),
            }),
        };

        if !text.is_empty() {
            let delta = ProviderUpdate::Delta(std::mem::take(&mut text));

            if commands
                .send(Command::Provider(run_id, delta))
                .await
                .is_err()
            {
                return;
            }
        }

        let Some(update) = update else {
            continue;
        };
        let terminal = matches!(update, ProviderUpdate::Complete | ProviderUpdate::Failed(_));

        if commands
            .send(Command::Provider(run_id, update))
            .await
            .is_err()
            || terminal
        {
            return;
        }
    }
}

/// Moves inputs that no earlier run answered to the end of the transcript, just
/// above the reply about to start, so a message that waited in the queue reads
/// after the replies it waited for instead of where it was typed.
fn place_new_inputs(session: &mut SessionSnapshot, inputs: &[MessageId]) {
    let waited = inputs
        .iter()
        .filter(|id| !session.is_started(**id))
        .copied()
        .collect::<Vec<_>>();
    if waited.is_empty() {
        return;
    }

    let tail_start = session.messages.len().saturating_sub(waited.len());
    if session.messages[tail_start..]
        .iter()
        .all(|message| waited.contains(&message.id))
    {
        return;
    }

    let (moved, kept) = std::mem::take(&mut session.messages)
        .into_iter()
        .partition::<Vec<_>, _>(|message| waited.contains(&message.id));

    session.messages = kept;
    session.messages.extend(moved);
}

/// Rejects instructions or chat context too long to send with every reply.
fn within_instructions_limit(text: &str) -> Result<(), ChatError> {
    if text.len() > MAX_INSTRUCTIONS_BYTES {
        return Err(ChatError::InstructionsTooLong {
            maximum: MAX_INSTRUCTIONS_BYTES,
        });
    }

    Ok(())
}

/// The part of a batch before the input being edited, which waits with everything after it.
fn held_back(mut inputs: Vec<MessageId>, held: Option<&MessageId>) -> Vec<MessageId> {
    if let Some(position) = held.and_then(|held| inputs.iter().position(|input| input == held)) {
        inputs.truncate(position);
    }

    inputs
}

/// How many queued inputs `batch` answers, counted from the front.
fn batch_len(session: &SessionSnapshot, batch: &Batch) -> usize {
    match batch {
        Batch::Through(target) => session
            .pending
            .iter()
            .position(|pending| pending.message_id == *target)
            .map_or_else(|| next_batch(session).len(), |end| end + 1),
        Batch::Next => next_batch(session).len(),
    }
}

/// Whether the automatic first-line title of `session` came from `input`, the
/// earliest input it was accepted with.
fn titled_from(session: &SessionSnapshot, input: &Message) -> bool {
    !session.title_edited
        && session.title == conversation_title(&input.content)
        && session
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .all(|message| message.created_at_ms >= input.created_at_ms)
}

/// Steering puts `target` first in line: right after the inputs of the turn it
/// interrupts, which it is answered with, and ahead of everything else queued, which
/// keeps waiting for the turns after. That turn is the `answering` inputs a summary
/// in progress was going to answer, a batch steering already joined, or an
/// unfinished attempt. The transcript
/// follows, so the steered message reads before the queued ones it went ahead of.
fn steer_first(session: &mut SessionSnapshot, target: MessageId, answering: Option<usize>) {
    let Some(from) = session
        .pending
        .iter()
        .position(|pending| pending.message_id == target)
    else {
        return;
    };
    let queued = session
        .pending
        .iter()
        .map(|pending| pending.message_id)
        .collect::<Vec<_>>();
    let unfinished = answering.unwrap_or_else(|| {
        let steered = session
            .steered_through
            .and_then(|end| queued.iter().position(|id| *id == end))
            .map(|end| end + 1);

        steered.unwrap_or_else(|| {
            session
                .runs
                .last()
                .filter(|run| run.status != RunStatus::Complete)
                .map(Run::inputs)
                .filter(|inputs| queued.starts_with(inputs))
                .map_or(0, <[MessageId]>::len)
        })
    });

    if from < unfinished {
        return;
    }

    let entry = session.pending.remove(from);
    session.pending.insert(unfinished, entry);

    let waiting = session.pending[unfinished + 1..]
        .iter()
        .map(|pending| pending.message_id)
        .collect::<HashSet<_>>();
    let first_waiting = session
        .messages
        .iter()
        .position(|message| waiting.contains(&message.id));
    let current = session
        .messages
        .iter()
        .position(|message| message.id == target);

    if let (Some(first_waiting), Some(current)) = (first_waiting, current)
        && current > first_waiting
    {
        let message = session.messages.remove(current);
        session.messages.insert(first_waiting, message);
    }
}

/// Whether a stopped, failed or interrupted turn still waits at the front of the queue.
fn has_unfinished_turn(session: &SessionSnapshot) -> bool {
    if session.steered_through.is_some() {
        return true;
    }

    let queued = session
        .pending
        .iter()
        .map(|pending| pending.message_id)
        .collect::<Vec<_>>();

    session
        .runs
        .last()
        .filter(|run| run.status != RunStatus::Complete)
        .map(Run::inputs)
        .is_some_and(|inputs| !inputs.is_empty() && queued.starts_with(inputs))
}

/// Steering answers every pending input through `target` in one run, so they all
/// adopt the steering input's connection and model. The boundary is stored, so the
/// batch holds until a run answers it.
fn steer_through(session: &mut SessionSnapshot, target: MessageId) {
    let Some(end) = session
        .pending
        .iter()
        .position(|pending| pending.message_id == target)
    else {
        return;
    };
    let selection = session.pending[end].selection.clone();

    for pending in &mut session.pending[..end] {
        pending.selection.clone_from(&selection);
    }
    session.steered_through = Some(target);
}

/// The saved failure text, which mentions the partial reply only when one exists.
fn presentable(error: &BackendError, partial: &str) -> String {
    if partial.trim().is_empty() {
        return error.message().to_owned();
    }

    format!("{} The partial reply was saved.", error.message())
}

/// A title failure with a fixed explanation.
fn untitled(message: &str) -> ChatError {
    ChatError::TitleFailed(ProviderError {
        message: message.to_owned(),
        retryable: true,
    })
}

fn respond<T>(reply: Reply<T>, result: Result<T, ChatError>) {
    let _ = reply.try_send(result);
}

fn now_ms() -> u64 {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    u64::try_from(milliseconds).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::path::PathBuf;
    use std::task::Context;

    use futures_util::task::{ArcWake, waker};

    use super::*;
    use crate::{BackendFuture, ChatStream, Provider};

    struct PendingBackend;

    impl Backend for PendingBackend {
        fn stream(&self, _request: ChatRequest) -> BackendFuture<'_> {
            Box::pin(async { Ok(Box::pin(futures_util::stream::pending()) as ChatStream) })
        }
    }

    #[tokio::test]
    async fn an_unread_update_is_replaced_only_by_news_of_the_same_conversation() {
        let (commands, _receiver) = async_channel::bounded(COMMAND_CAPACITY);
        let mut worker = Worker {
            store: Store::open(Path::new(":memory:")).expect("in-memory store"),
            backend: Arc::new(PendingBackend),
            runtime: Handle::current(),
            config: EngineConfig::default(),
            commands,
            active: None,
            subscribers: Vec::new(),
            held: HashMap::new(),
            instructions: String::new(),
            fast_models: Vec::new(),
            reasoning_efforts: Vec::new(),
            titles: HashMap::new(),
            unsaved: HashMap::new(),
        };
        let (sender, events) = async_channel::bounded(SUBSCRIBER_BACKLOG);
        worker.subscribers.push((sender, events.clone()));
        let first = SessionSnapshot::new("first".into(), now_ms());
        let second = SessionSnapshot::new("second".into(), now_ms());
        let mut finished = first.clone();
        finished.title = "first, finished".into();

        worker.publish(EngineEvent::SessionChanged(first));
        worker.publish(EngineEvent::SessionChanged(second.clone()));
        worker.publish(EngineEvent::SessionChanged(finished.clone()));

        let unread: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(
            unread,
            [
                EngineEvent::SessionChanged(second),
                EngineEvent::SessionChanged(finished),
            ]
        );
    }

    #[tokio::test]
    async fn reply_status_survives_a_full_backlog_and_only_matching_deletion_stops_it() {
        let engine = ChatEngine::open(":memory:", Arc::new(PendingBackend), &Handle::current())
            .await
            .expect("engine");
        let first = engine.create_session("First".into()).await.expect("first");
        let events = engine.subscribe().await.expect("events");
        let slow = engine.subscribe().await.expect("slow subscriber");
        let selection = ModelSelection {
            model: "fixture".into(),
            ..ModelSelection::default()
        };
        engine
            .submit(first.id, "Question".into(), InputMode::Queue, selection)
            .await
            .expect("submit");
        let other = engine.create_session("Other".into()).await.expect("other");
        engine.delete_session(other.id).await.expect("delete other");
        for number in 0..65 {
            engine
                .create_session(number.to_string())
                .await
                .expect("create");
        }

        assert_eq!(
            events.try_recv(),
            Ok(EngineEvent::ReplyStatus {
                session: first.id,
                status: RunStatus::Running
            })
        );
        assert_eq!(events.len(), 64, "the status did not cost a snapshot slot");
        engine.delete_session(first.id).await.expect("delete");
        assert_eq!(
            slow.try_recv(),
            Ok(EngineEvent::ReplyStatus {
                session: first.id,
                status: RunStatus::Stopped,
            })
        );
        assert_eq!(slow.len(), 64);
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .all(|event| !matches!(event, EngineEvent::ReplyStatus { .. })),
            "no synthetic stop when the subscriber has already seen the status"
        );
        engine.shutdown().await.expect("shutdown");
    }

    #[test]
    fn streamed_text_folds_into_the_unread_event_it_continues() {
        let run = RunId::new();
        let mut streaming = SessionSnapshot::new("streaming".into(), 0);
        streaming.messages.push(Message {
            id: MessageId::new(),
            role: Role::Assistant,
            content: "Hel".into(),
            status: MessageStatus::Streaming,
            created_at_ms: 0,
            run_id: Some(run),
            images: Vec::new(),
        });
        let id = streaming.id;
        let streamed = |from: usize, text: &str| EngineEvent::ReplyStreamed {
            session: id,
            run,
            from,
            text: text.into(),
        };
        let other = SessionSnapshot::new("other".into(), 0);
        let mut unread = vec![
            EngineEvent::SessionChanged(streaming),
            EngineEvent::SessionChanged(other),
        ];

        assert!(absorbs(&mut unread, &streamed(3, "lo")));
        assert!(
            !absorbs(&mut unread, &streamed(9, "!")),
            "a gap is kept apart"
        );
        let EngineEvent::SessionChanged(folded) = &unread[0] else {
            panic!("the snapshot stays first");
        };
        assert_eq!(folded.messages[0].content, "Hello");

        let mut unread = vec![streamed(5, ",")];
        assert!(absorbs(&mut unread, &streamed(6, " world")));
        assert_eq!(unread, [streamed(5, ", world")]);
    }

    #[tokio::test]
    async fn terminal_failure_emits_once_without_transcript_or_request_data() {
        let (commands, _receiver) = async_channel::bounded(COMMAND_CAPACITY);
        let mut worker = Worker {
            store: Store::open(Path::new(":memory:")).expect("in-memory store"),
            backend: Arc::new(PendingBackend),
            runtime: Handle::current(),
            config: EngineConfig::default(),
            commands,
            active: None,
            subscribers: Vec::new(),
            held: HashMap::new(),
            instructions: String::new(),
            fast_models: Vec::new(),
            reasoning_efforts: Vec::new(),
            titles: HashMap::new(),
            unsaved: HashMap::new(),
        };
        let session = SessionSnapshot::new("private-session-marker".into(), now_ms());
        worker
            .commit(&session, JournalEvent::Created)
            .expect("create session");
        worker
            .accept(
                session.id,
                "private-user-marker".into(),
                InputMode::Queue,
                ModelSelection {
                    provider: Provider::OpenAi,
                    model: "private-model-marker".into(),
                    account_id: Some("private-account-marker".into()),
                    display_name: None,
                },
                Vec::new(),
            )
            .expect("accept input");
        worker.start(session.id, Batch::Next).expect("start run");
        let run_id = worker.active.as_ref().expect("active run").run_id;
        let error = BackendError::new(FailureKind::Authentication, "fake-token-marker")
            .during(crate::Operation::Inference)
            .with_http_status(401)
            .with_provider_code("private-provider-code-marker");

        let output = crate::failure::tests::capture(|| {
            worker
                .update(run_id, ProviderUpdate::Delta("private-reply-marker".into()))
                .expect("partial output");
            worker
                .update(run_id, ProviderUpdate::Failed(error.clone()))
                .expect("terminal failure");
            worker
                .update(run_id, ProviderUpdate::Failed(error))
                .expect("stale terminal event");
            worker.finish(Ending::Stopped).expect("already stopped");
        });

        assert_eq!(
            output.lines().count(),
            1,
            "stale envelopes and stop must not duplicate the event"
        );
        assert!(output.contains("halfstep::diagnostics"));
        assert!(output.contains("kind=Authentication"));
        assert!(output.contains("operation=Inference"));
        assert!(output.contains("http_status=401"));
        assert!(output.contains("provider_code=Unrecognized"));
        assert!(!output.contains("private-"));
        assert!(!output.contains("fake-token-marker"));
        assert!(!output.contains(&run_id.to_string()));
        assert!(!output.contains(&session.id.to_string()));
    }

    struct ReadyWake {
        ready: Sender<()>,
    }

    impl ArcWake for ReadyWake {
        fn wake_by_ref(signal: &Arc<Self>) {
            let _ = signal.ready.try_send(());
        }
    }

    struct OpenBackend {
        dropped: Sender<()>,
    }

    impl Backend for OpenBackend {
        fn stream(&self, _request: ChatRequest) -> BackendFuture<'_> {
            Box::pin(async { Ok(Box::pin(futures_util::stream::pending()) as ChatStream) })
        }
    }

    impl Drop for OpenBackend {
        fn drop(&mut self) {
            let _ = self.dropped.try_send(());
        }
    }

    #[test]
    fn canceling_open_after_ready_wake_releases_the_worker() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("build bounded test runtime");
        let released = runtime.block_on(async {
            let (release, blocked) = async_channel::bounded(1);
            let (started, blocker_started) = async_channel::bounded(1);
            runtime.spawn_blocking(move || {
                let _ = started.send_blocking(());
                let _ = blocked.recv_blocking();
            });
            blocker_started.recv().await.expect("blocking gate started");
            let (ready, ready_wake) = async_channel::bounded(1);
            let (dropped, worker_dropped) = async_channel::bounded(1);
            let signal = waker(Arc::new(ReadyWake { ready }));
            let mut context = Context::from_waker(&signal);
            let mut opening = Box::pin(ChatEngine::open(
                ":memory:",
                Arc::new(OpenBackend { dropped }),
                runtime.handle(),
            ));
            assert!(
                opening.as_mut().poll(&mut context).is_pending(),
                "the gated worker cannot be ready on the first poll"
            );

            release.try_send(()).expect("release initialization worker");
            let woke = tokio::time::timeout(Duration::from_secs(5), ready_wake.recv())
                .await
                .is_ok();
            drop(opening);

            woke && tokio::time::timeout(Duration::from_secs(5), worker_dropped.recv())
                .await
                .is_ok()
        });

        // A failed ownership regression must not hang the test process during Runtime::drop.
        runtime.shutdown_timeout(Duration::from_secs(1));
        assert!(
            released,
            "canceling open after readiness must close the command channel and drop its blocking worker"
        );
    }

    struct TitleBackend;

    impl Backend for TitleBackend {
        fn stream(&self, _request: ChatRequest) -> BackendFuture<'_> {
            Box::pin(async { Ok(Box::pin(futures_util::stream::pending()) as ChatStream) })
        }

        fn title_model(&self, chat: &ModelSelection) -> Option<ModelSelection> {
            Some(chat.clone())
        }
    }

    #[tokio::test]
    async fn a_canceled_title_request_cannot_answer_a_later_one() {
        let engine = ChatEngine::open(":memory:", Arc::new(TitleBackend), &Handle::current())
            .await
            .expect("open in-memory fixture");
        let session = engine
            .create_session("Stale title".to_owned())
            .await
            .expect("create");
        let selection = ModelSelection {
            provider: Provider::OpenAi,
            model: "fixture".to_owned(),
            account_id: None,
            display_name: None,
        };
        engine
            .submit(
                session.id,
                "Plan a trip".to_owned(),
                InputMode::Queue,
                selection,
            )
            .await
            .expect("submit");
        let before = engine.session(session.id).await.expect("load");
        let (reply, regenerated) = async_channel::bounded(1);
        engine
            .inner
            .commands
            .send(Command::RegenerateTitle(session.id, reply))
            .await
            .expect("ask for a title");

        engine
            .inner
            .commands
            .send(Command::Titled(
                session.id,
                RunId::new(),
                Ok(Some("Stale title".to_owned())),
            ))
            .await
            .expect("inject a result from a canceled request");
        let after = engine.session(session.id).await.expect("barrier");

        assert_eq!(after.title, before.title);
        assert!(
            regenerated.is_empty(),
            "the live request is still waited for"
        );
        let renamed = engine
            .rename_session(session.id, "Trip".to_owned())
            .await
            .expect("rename");
        let answered = regenerated
            .recv()
            .await
            .expect("answered")
            .expect("renamed");
        assert_eq!(answered.title, renamed.title);
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn deleting_a_streaming_conversation_ignores_its_late_updates() {
        let engine = ChatEngine::open(":memory:", Arc::new(PendingBackend), &Handle::current())
            .await
            .expect("open in-memory fixture");
        let events = engine.subscribe().await.expect("subscribe");
        let selection = ModelSelection {
            provider: Provider::OpenAi,
            model: "fixture".to_owned(),
            account_id: None,
            display_name: None,
        };
        let deleted = engine
            .create_session("Deleted".to_owned())
            .await
            .expect("create");
        engine
            .submit(
                deleted.id,
                "Question".to_owned(),
                InputMode::Queue,
                selection.clone(),
            )
            .await
            .expect("submit");
        let run_id = engine.session(deleted.id).await.expect("load").runs[0].id;
        engine.delete_session(deleted.id).await.expect("delete");
        while events.try_recv().is_ok() {}

        for update in [
            ProviderUpdate::Delta("late".to_owned()),
            ProviderUpdate::Checkpoint,
            ProviderUpdate::Complete,
        ] {
            engine
                .inner
                .commands
                .send(Command::Provider(run_id, update))
                .await
                .expect("inject a late update");
        }

        assert!(matches!(
            engine.session(deleted.id).await,
            Err(ChatError::NotFound(_))
        ));
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).all(|event| match event {
                EngineEvent::SessionChanged(session) => session.id != deleted.id,
                EngineEvent::ReplyStreamed { session, .. }
                | EngineEvent::ReplyStatus { session, .. } => session != deleted.id,
                EngineEvent::SessionDeleted(_) => true,
                EngineEvent::StorageFailed(_) => false,
            }),
            "late updates neither revive nor fail the deleted conversation"
        );
        let next = engine
            .create_session("Next".to_owned())
            .await
            .expect("create");
        engine
            .submit(next.id, "Next".to_owned(), InputMode::Queue, selection)
            .await
            .expect("submit");
        let running = engine.session(next.id).await.expect("load");
        assert_eq!(running.runs[0].status, RunStatus::Running);
        engine.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn stale_run_envelopes_are_ignored_after_steering() {
        let engine = ChatEngine::open(":memory:", Arc::new(PendingBackend), &Handle::current())
            .await
            .expect("open in-memory fixture");
        let session = engine
            .create_session("Stale envelopes".to_owned())
            .await
            .expect("create");
        let selection = ModelSelection {
            provider: Provider::OpenAi,
            model: "fixture".to_owned(),
            account_id: None,
            display_name: None,
        };
        engine
            .submit(
                session.id,
                "Original".to_owned(),
                InputMode::Queue,
                selection.clone(),
            )
            .await
            .expect("submit original");
        let original = engine.session(session.id).await.expect("load original");
        let stale_id = original.runs[0].id;
        engine
            .submit(
                session.id,
                "Replacement".to_owned(),
                InputMode::Steer,
                selection,
            )
            .await
            .expect("steer");
        let replacement = engine.session(session.id).await.expect("load replacement");
        assert_ne!(replacement.runs[1].id, stale_id);

        engine
            .inner
            .commands
            .send(Command::Provider(
                stale_id,
                ProviderUpdate::Delta("STALE".to_owned()),
            ))
            .await
            .expect("inject already queued stale delta");
        engine
            .inner
            .commands
            .send(Command::Provider(stale_id, ProviderUpdate::Complete))
            .await
            .expect("inject already queued stale completion");
        let current = engine
            .session(session.id)
            .await
            .expect("barrier after stale updates");

        assert_eq!(
            current, replacement,
            "neither old text nor old completion may mutate the new run"
        );
        engine.shutdown().await.expect("shutdown");
    }

    struct RecordingBackend {
        attempts: Sender<RunId>,
    }

    impl Backend for RecordingBackend {
        fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
            self.attempts.try_send(request.run_id).expect("record run");

            PendingBackend.stream(request)
        }
    }

    struct TemporaryDatabase(PathBuf);

    impl TemporaryDatabase {
        fn stored(&self, id: SessionId) -> SessionSnapshot {
            Store::open(&self.0)
                .expect("open the stored database")
                .load(id)
                .expect("load the stored conversation")
        }
    }

    impl Drop for TemporaryDatabase {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    #[tokio::test]
    async fn shutdown_saves_an_uncheckpointed_partial_reply_and_reopening_starts_no_work() {
        let database = TemporaryDatabase(std::env::temp_dir().join(format!(
            "halfstep-core-worker-{}.sqlite",
            uuid::Uuid::new_v4()
        )));
        let (attempts, attempted) = async_channel::unbounded();
        let backend: Arc<dyn Backend> = Arc::new(RecordingBackend { attempts });
        let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
            .await
            .expect("open");
        let session = engine
            .create_session("Shutdown".to_owned())
            .await
            .expect("create");
        let input = engine
            .submit(
                session.id,
                "Explain tides".to_owned(),
                InputMode::Queue,
                ModelSelection {
                    provider: Provider::OpenAi,
                    model: "fixture".to_owned(),
                    account_id: None,
                    display_name: None,
                },
            )
            .await
            .expect("submit");
        let run_id = tokio::time::timeout(Duration::from_secs(5), attempted.recv())
            .await
            .expect("the reply is requested")
            .expect("the backend remains open");

        engine
            .inner
            .commands
            .send(Command::Provider(
                run_id,
                ProviderUpdate::Delta("Tides come from".to_owned()),
            ))
            .await
            .expect("inject streamed text without a checkpoint");
        let streaming = engine
            .session(session.id)
            .await
            .expect("barrier after the delta");

        assert_eq!(streaming.messages[1].content, "Tides come from");
        assert_eq!(
            database.stored(session.id).messages[1].content,
            "",
            "neither the snapshot nor the journal holds the text before shutdown"
        );

        engine.shutdown().await.expect("shutdown mid-reply");

        let saved = database.stored(session.id);
        assert_eq!(saved.messages[1].content, "Tides come from");
        assert_eq!(saved.messages[1].status, MessageStatus::Interrupted);
        assert_eq!(saved.runs.len(), 1);
        assert_eq!(saved.runs[0].status, RunStatus::Stopped);
        assert!(saved.paused);
        assert_eq!(saved.pending.len(), 1);
        assert_eq!(saved.pending[0].message_id, input.message_id);

        let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
            .await
            .expect("reopen");
        let loaded = reopened.session(session.id).await.expect("load reopened");

        assert_eq!(
            loaded, saved,
            "reopening neither recovers nor restarts a gracefully stopped reply"
        );
        assert!(attempted.is_empty(), "reopening must wait for Resume");
        reopened.shutdown().await.expect("shutdown reopened engine");
    }
}
