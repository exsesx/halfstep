use std::path::PathBuf;
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatError, ChatRequest, ChatStream,
    EngineConfig, EngineEvent, EngineSettings, FailureKind, InputMode, MAX_INSTRUCTIONS_BYTES,
    MessageStatus, ModelSelection, Provider, RequestPurpose, Role, RunStatus, SessionId,
    SessionSnapshot, StreamEvent, WorkingState, WorkingStateKind,
};
use tokio::runtime::Handle;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);

        Self(std::env::temp_dir().join(format!(
            "halfstep-core-{}-{sequence}.sqlite",
            std::process::id()
        )))
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
    }
}

struct TestBackend {
    requests: Sender<Attempt>,
}

struct Attempt {
    request: ChatRequest,
    output: Sender<Result<StreamEvent, BackendError>>,
}

impl Backend for TestBackend {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        Box::pin(async move {
            let (output, receiver) = async_channel::bounded(8);
            self.requests
                .send(Attempt { request, output })
                .await
                .map_err(|_| {
                    BackendError::new(FailureKind::Interrupted, "test controller closed")
                })?;
            let stream = futures_util::stream::unfold(receiver, |receiver| async move {
                receiver.recv().await.ok().map(|event| (event, receiver))
            });

            Ok(Box::pin(stream) as ChatStream)
        })
    }
}

fn backend() -> (Arc<dyn Backend>, Receiver<Attempt>) {
    let (requests, receiver) = async_channel::bounded(8);

    (Arc::new(TestBackend { requests }), receiver)
}

fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::OpenAi,
        model: "fixture-model".to_owned(),
        account_id: None,
        display_name: None,
    }
}

async fn next_attempt(requests: &Receiver<Attempt>) -> Attempt {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("provider attempt should be scheduled")
        .expect("test backend remains open")
}

async fn assert_stream_dropped(attempt: &Attempt) {
    tokio::time::timeout(Duration::from_secs(5), attempt.output.closed())
        .await
        .expect("canceling a reply must drop its provider stream");
}

async fn wait_for(
    events: &Receiver<EngineEvent>,
    condition: impl Fn(&SessionSnapshot) -> bool,
) -> SessionSnapshot {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(session) = support::follow(events.recv().await.expect("worker stays open"))
                && condition(&session)
            {
                return session;
            }
        }
    })
    .await
    .expect("expected session transition should occur")
}

async fn complete(attempt: &Attempt, text: &str) {
    attempt
        .output
        .send(Ok(StreamEvent::TextDelta(text.to_owned())))
        .await
        .expect("active stream accepts text");
    attempt
        .output
        .send(Ok(StreamEvent::Completed {
            finish_reason: Some("stop".to_owned()),
        }))
        .await
        .expect("active stream accepts terminal event");
}

#[tokio::test]
async fn accepted_inputs_and_partial_survive_restart_without_automatic_work() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open test storage");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Restart fixture".to_owned())
        .await
        .expect("create session");
    let accepted = engine
        .submit(
            session.id,
            "First request".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("accept first request");
    let first = next_attempt(&requests).await;

    let connection = rusqlite::Connection::open(&database.0).expect("inspect committed storage");
    let persisted: String = connection
        .query_row(
            "SELECT snapshot FROM snapshots WHERE session_id = ?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .expect("accepted input is durable before provider runs");
    let persisted: SessionSnapshot = serde_json::from_str(&persisted).expect("decode snapshot");
    assert!(
        persisted
            .messages
            .iter()
            .any(|message| message.id == accepted.message_id && message.content == "First request")
    );

    first
        .output
        .send(Ok(StreamEvent::TextDelta("Retained partial".to_owned())))
        .await
        .expect("send partial");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == "Retained partial")
    })
    .await;
    engine
        .submit(
            session.id,
            "Queued second request".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("commit queued follow-up and current partial");
    let running = engine
        .session(session.id)
        .await
        .expect("capture crash fixture");
    assert_eq!(running.pending.len(), 2);
    assert_eq!(running.runs[0].status, RunStatus::Running);

    engine.shutdown().await.expect("release first worker");
    connection
        .execute(
            "UPDATE snapshots SET snapshot = ?1 WHERE session_id = ?2",
            rusqlite::params![
                serde_json::to_string(&running).expect("serialize fixture"),
                session.id.to_string()
            ],
        )
        .expect("restore exact pre-crash durable state");
    drop(connection);
    let restarted = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen");
    let recovered = restarted
        .session(session.id)
        .await
        .expect("recover session");
    assert!(recovered.paused);
    assert_eq!(recovered.pending.len(), 2);
    assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
    assert_eq!(recovered.messages[1].content, "Retained partial");
    assert_eq!(recovered.messages[1].status, MessageStatus::Interrupted);
    assert!(
        requests.try_recv().is_err(),
        "restart must not contact a provider"
    );

    let events = restarted
        .subscribe()
        .await
        .expect("subscribe after restart");
    restarted
        .resume(session.id)
        .await
        .expect("explicitly resume");
    let resumed = next_attempt(&requests).await;
    assert!(
        resumed
            .request
            .messages
            .iter()
            .any(|message| message.content == "Retained partial")
    );
    assert!(
        !resumed
            .request
            .messages
            .iter()
            .any(|message| message.content == "Queued second request")
    );
    complete(&resumed, "Completed first answer").await;
    let second = next_attempt(&requests).await;
    assert_eq!(
        second
            .request
            .messages
            .last()
            .expect("queued user follows the preceding answer")
            .content,
        "Queued second request"
    );
    assert!(
        second
            .request
            .messages
            .iter()
            .any(|message| message.content == "Queued second request")
    );
    complete(&second, "Completed second answer").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert_eq!(
        finished.runs.last().expect("second run").status,
        RunStatus::Complete
    );
    restarted.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stop_pauses_the_queue_and_steering_goes_ahead_of_it() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Queue fixture".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Original".to_owned(), InputMode::Queue, model())
        .await
        .expect("submit");
    let old = next_attempt(&requests).await;
    old.output
        .send(Ok(StreamEvent::TextDelta("Partial original".to_owned())))
        .await
        .expect("partial");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == "Partial original")
    })
    .await;
    engine
        .submit(
            session.id,
            "Later follow-up".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue follow-up");
    old.output
        .send(Ok(StreamEvent::TextDelta(
            " remains assistant text".to_owned(),
        )))
        .await
        .expect("stream continues while input queues");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content.ends_with("remains assistant text"))
    })
    .await;
    let stopped = engine.stop(session.id).await.expect("stop");

    assert_stream_dropped(&old).await;
    assert!(stopped.paused);
    assert_eq!(stopped.pending.len(), 2);
    assert_eq!(
        stopped.messages[2].content, "Later follow-up",
        "queued input must not receive assistant deltas"
    );
    assert!(
        requests.try_recv().is_err(),
        "Stop must not execute queued work"
    );

    engine
        .submit(
            session.id,
            "Use metric units".to_owned(),
            InputMode::Steer,
            model(),
        )
        .await
        .expect("steering resumes the paused queue");
    let steered = next_attempt(&requests).await;
    let contents = steered
        .request
        .messages
        .iter()
        .map(|message| (message.role, message.content.as_str()))
        .collect::<Vec<_>>();
    assert_ne!(old.request.run_id, steered.request.run_id);
    assert_eq!(contents.len(), 3, "{contents:?}");
    assert_eq!(contents[0], (Role::User, "Original"));
    assert_eq!(contents[1].0, Role::Assistant);
    assert!(
        contents[1]
            .1
            .starts_with("Partial original remains assistant text\n\n[")
    );
    assert!(
        contents[1]
            .1
            .contains("stopped this reply before it finished")
    );
    assert_eq!(
        contents[2],
        (Role::User, "Use metric units"),
        "the steer answers with the stopped input; the queued follow-up waits"
    );

    complete(&steered, "One metric answer").await;
    let follow_up = next_attempt(&requests).await;
    assert_eq!(
        follow_up
            .request
            .messages
            .last()
            .map(|message| message.content.as_str()),
        Some("Later follow-up"),
        "the queue continues after the steered turn"
    );
    complete(&follow_up, "Follow-up answer").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert!(
        finished
            .messages
            .iter()
            .all(|message| !message.content.contains("Halfstep note")),
        "the interruption note is request-only"
    );
    assert!(finished.working_state.is_empty());
    assert_eq!(finished.runs.len(), 3);
    assert_eq!(finished.runs[0].status, RunStatus::Stopped);
    assert_eq!(finished.runs[1].inputs().len(), 2);
    assert!(
        requests.try_recv().is_err(),
        "every input was answered once"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn actual_role_history_pins_and_new_sessions_stay_isolated() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Private session".to_owned())
        .await
        .expect("create");
    let input = engine
        .submit(
            session.id,
            "Give two private choices".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let first = next_attempt(&requests).await;
    complete(&first, "First: tea\nSecond: coffee").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    engine
        .pin(
            session.id,
            input.message_id,
            "Private goal: choose tea".to_owned(),
        )
        .await
        .expect("pin");
    engine
        .submit(
            session.id,
            "Make the second one shorter".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("follow-up");
    let second = next_attempt(&requests).await;
    let roles: Vec<Role> = second
        .request
        .messages
        .iter()
        .map(|message| message.role)
        .collect();
    assert_eq!(
        roles,
        vec![Role::System, Role::User, Role::Assistant, Role::User]
    );
    assert_eq!(
        second.request.messages[2].content,
        "First: tea\nSecond: coffee"
    );
    assert!(
        second.request.messages[0]
            .content
            .contains(&input.message_id.to_string())
    );

    let fresh = engine
        .create_session("New session".to_owned())
        .await
        .expect("new isolated conversation stops old work");
    engine
        .submit(
            fresh.id,
            "Fresh question".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit fresh");
    let fresh_attempt = next_attempt(&requests).await;
    assert_eq!(fresh_attempt.request.messages.len(), 1);
    assert_eq!(fresh_attempt.request.messages[0].content, "Fresh question");
    let old = engine
        .session(session.id)
        .await
        .expect("old history retained");
    assert!(old.paused);
    assert_eq!(old.working_state.len(), 1);
    assert!(fresh.working_state.is_empty());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn provider_failure_and_unterminated_eof_preserve_partial_without_success() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Failure fixture".to_owned())
        .await
        .expect("create");
    engine
        .submit(
            session.id,
            "Please answer".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let first = next_attempt(&requests).await;
    first
        .output
        .send(Ok(StreamEvent::TextDelta("Useful partial".to_owned())))
        .await
        .expect("partial");
    first
        .output
        .send(Err(BackendError::new(
            FailureKind::Network,
            "fixture disconnect",
        )
        .retryable()))
        .await
        .expect("failure");
    let failed = wait_for(&events, |session| {
        session
            .runs
            .last()
            .is_some_and(|run| run.status == RunStatus::Failed)
    })
    .await;
    assert!(failed.paused);
    assert_eq!(failed.pending.len(), 1);
    assert_eq!(failed.messages[1].content, "Useful partial");
    assert_eq!(failed.messages[1].status, MessageStatus::Failed);

    engine.resume(session.id).await.expect("retry explicitly");
    let eof = next_attempt(&requests).await;
    eof.output.close();
    let failed = wait_for(&events, |session| {
        session.runs.last().is_some_and(|run| {
            run.error
                .as_ref()
                .is_some_and(|error| error.contains("without a completion event"))
        })
    })
    .await;
    assert_eq!(
        failed.runs.last().expect("EOF run").status,
        RunStatus::Failed
    );
    assert!(!failed.pending.is_empty());

    engine
        .resume(session.id)
        .await
        .expect("retry explicitly again");
    let final_attempt = next_attempt(&requests).await;
    complete(&final_attempt, "Whole answer").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert_eq!(
        finished.messages.last().expect("final answer").status,
        MessageStatus::Complete
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn context_budget_blocks_without_silently_discarding_accepted_history() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open_with_config(
        &database.0,
        backend,
        &Handle::current(),
        EngineConfig {
            context_budget_bytes: Some(16),
            response_limit_bytes: 1024,
            ..EngineConfig::default()
        },
    )
    .await
    .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Budget fixture".to_owned())
        .await
        .expect("create");
    let text = "This complete accepted input exceeds the explicit budget";
    engine
        .submit(session.id, text.to_owned(), InputMode::Queue, model())
        .await
        .expect("input remains accepted even if context is blocked");
    let blocked = wait_for(&events, |session| session.last_error.is_some()).await;
    assert!(blocked.paused);
    assert_eq!(blocked.messages[0].content, text);
    assert_eq!(blocked.pending.len(), 1);
    assert!(
        blocked
            .last_error
            .expect("actionable error")
            .contains("shorten it or choose a model with a larger context window")
    );
    assert!(requests.try_recv().is_err());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn export_and_delete_cover_history_working_state_and_journal() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Export fixture".to_owned())
        .await
        .expect("create");
    let input = engine
        .submit(
            session.id,
            "Retain until I delete".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let attempt = next_attempt(&requests).await;
    complete(&attempt, "Retained answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    engine
        .pin(session.id, input.message_id, "Protected fact".to_owned())
        .await
        .expect("pin");
    let exported: serde_json::Value =
        serde_json::from_str(&engine.export_session(session.id).await.expect("export"))
            .expect("valid JSON");
    assert_eq!(exported["schema_version"], 5);
    assert_eq!(
        exported["session"]["messages"][1]["content"],
        "Retained answer"
    );
    assert_eq!(
        exported["session"]["working_state"][0]["content"],
        "Protected fact"
    );
    assert!(
        exported["journal"]
            .as_array()
            .expect("journal array")
            .iter()
            .any(|event| event["kind"] == "accepted")
    );

    engine
        .delete_session(session.id)
        .await
        .expect("delete explicitly");
    assert!(
        matches!(engine.session(session.id).await, Err(ChatError::NotFound(id)) if id == session.id)
    );
    assert!(engine.list_sessions().await.expect("list").is_empty());
    let connection = rusqlite::Connection::open(&database.0).expect("inspect deletion");
    let remaining: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE session_id = ?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .expect("count journal");
    assert_eq!(remaining, 0);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn active_session_switch_and_response_limit_leave_explicit_state() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open_with_config(
        &database.0,
        backend,
        &Handle::current(),
        EngineConfig {
            context_budget_bytes: Some(1024),
            response_limit_bytes: 8,
            ..EngineConfig::default()
        },
    )
    .await
    .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let first = engine
        .create_session("First".to_owned())
        .await
        .expect("create first");
    let second = engine
        .create_session("Second".to_owned())
        .await
        .expect("create second");

    assert!(matches!(
        engine
            .submit(
                first.id,
                "Draft".to_owned(),
                InputMode::Queue,
                ModelSelection::default()
            )
            .await,
        Err(ChatError::EmptyModel)
    ));
    assert!(
        engine
            .session(first.id)
            .await
            .expect("load rejected input session")
            .messages
            .is_empty()
    );

    engine
        .submit(
            first.id,
            "First question".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("start first session");
    let _first_attempt = next_attempt(&requests).await;
    engine
        .submit(
            second.id,
            "Second question".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("switch active session");
    let second_attempt = next_attempt(&requests).await;
    assert!(
        engine
            .session(first.id)
            .await
            .expect("retained first")
            .paused
    );
    assert_eq!(second_attempt.request.messages.len(), 1);
    second_attempt
        .output
        .send(Ok(StreamEvent::TextDelta("partial".to_owned())))
        .await
        .expect("within limit");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == "partial")
    })
    .await;
    second_attempt
        .output
        .send(Ok(StreamEvent::TextDelta(" exceeds".to_owned())))
        .await
        .expect("cross limit");
    let bounded = wait_for(&events, |session| {
        session
            .last_error
            .as_ref()
            .is_some_and(|error| error.contains("response exceeded"))
    })
    .await;
    assert!(bounded.paused);
    assert_eq!(
        bounded.messages.last().expect("partial answer").content,
        "partial"
    );
    assert_eq!(
        bounded.messages.last().expect("partial answer").status,
        MessageStatus::Failed
    );
    engine.shutdown().await.expect("shutdown");
}

/// Far beyond any schema this build migrates to.
const FUTURE_SCHEMA: i64 = 1_000;

#[tokio::test]
async fn newer_schema_is_rejected_before_modification() {
    let database = TestDb::new();
    let connection = rusqlite::Connection::open(&database.0).expect("create future schema");
    connection
        .pragma_update(None, "user_version", FUTURE_SCHEMA)
        .expect("set future schema");
    let (backend, requests) = backend();
    let result = ChatEngine::open(&database.0, backend, &Handle::current()).await;

    assert!(matches!(
        result,
        Err(ChatError::UnsupportedSchema {
            found: FUTURE_SCHEMA
        })
    ));
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("inspect preserved schema");
    assert_eq!(version, FUTURE_SCHEMA);
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn default_budget_sends_every_earlier_turn() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Long history".to_owned())
        .await
        .expect("create");

    for turn in 0..24 {
        engine
            .submit(
                session.id,
                format!("question {turn}"),
                InputMode::Queue,
                model(),
            )
            .await
            .expect("submit");
        let attempt = next_attempt(&requests).await;
        assert_eq!(
            attempt.request.messages.len(),
            turn * 2 + 1,
            "turn {turn} must retain all prior role messages"
        );

        if turn > 0 {
            assert_eq!(attempt.request.messages[1].content, "answer 0");
        }

        complete(&attempt, &format!("answer {turn}")).await;
        wait_for(&events, |session| session.pending.is_empty()).await;
    }

    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn explicit_resume_rebinds_failed_input_without_changing_other_queued_selections() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Model recovery".to_owned())
        .await
        .expect("create");
    let original = model();
    engine
        .submit(
            session.id,
            "First request".to_owned(),
            InputMode::Queue,
            original.clone(),
        )
        .await
        .expect("submit first");
    let first = next_attempt(&requests).await;
    engine
        .submit(
            session.id,
            "Queued request".to_owned(),
            InputMode::Queue,
            original.clone(),
        )
        .await
        .expect("queue second");
    first
        .output
        .send(Err(BackendError::new(
            FailureKind::ModelUnavailable,
            "model is unavailable; choose another model",
        )))
        .await
        .expect("report unavailable model");
    wait_for(&events, |session| {
        session.paused && session.last_error.is_some()
    })
    .await;

    assert!(matches!(
        engine
            .resume_with_selection(session.id, ModelSelection::default())
            .await,
        Err(ChatError::EmptyModel)
    ));
    let still_paused = engine
        .session(session.id)
        .await
        .expect("load after rejected override");
    assert!(still_paused.paused);
    assert_eq!(still_paused.pending[0].selection, original);

    let replacement = ModelSelection {
        provider: Provider::ChatGpt,
        model: "available-account-model".to_owned(),
        account_id: Some("registration-a".to_owned()),
        display_name: None,
    };
    let resumed = engine
        .resume_with_selection(session.id, replacement.clone())
        .await
        .expect("explicitly retry with new provider/model/account");
    assert_eq!(resumed.pending[0].selection, replacement);
    assert_eq!(resumed.pending[1].selection, original);
    assert_eq!(
        resumed.runs[0].selection, original,
        "historical attempts retain their original selection"
    );
    let retry = next_attempt(&requests).await;
    assert_eq!(retry.request.selection, replacement);
    complete(&retry, "Recovered answer").await;
    let queued = next_attempt(&requests).await;
    assert_eq!(
        queued.request.selection, original,
        "explicit retry only rebinds the unfinished head"
    );
    complete(&queued, "Queued answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn context_blocked_input_can_be_removed_from_the_queue_before_it_runs() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open_with_config(
        &database.0,
        backend,
        &Handle::current(),
        EngineConfig {
            context_budget_bytes: Some(256),
            response_limit_bytes: 1024,
            ..EngineConfig::default()
        },
    )
    .await
    .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create");
    let blocked_text = "x".repeat(300);
    let blocked = engine
        .submit(session.id, blocked_text.clone(), InputMode::Queue, model())
        .await
        .expect("accept oversized input");
    let state = wait_for(&events, |session| session.last_error.is_some()).await;
    assert!(
        state.runs.is_empty(),
        "budget failure must occur before provider execution"
    );
    assert!(requests.try_recv().is_err());

    engine
        .submit(
            session.id,
            "Replacement".to_owned(),
            InputMode::Steer,
            model(),
        )
        .await
        .expect("steer accepts input");
    let steered = next_attempt(&requests).await;
    assert!(
        steered
            .request
            .messages
            .iter()
            .all(|message| message.content != blocked_text),
        "the steer goes ahead of the oversized input, which keeps its place"
    );
    complete(&steered, "Steered answer").await;
    let still_blocked = wait_for(&events, |session| session.paused).await;
    assert_eq!(still_blocked.pending.len(), 1);

    let removed = engine
        .remove_queued(session.id, blocked.message_id)
        .await
        .expect("withdraw the oversized input");
    assert!(
        removed
            .messages
            .iter()
            .all(|message| message.id != blocked.message_id)
    );
    assert!(removed.pending.is_empty());
    assert_eq!(
        removed.title, "Replacement",
        "the title no longer comes from the withdrawn input"
    );
    let exported = engine.export_session(session.id).await.expect("export");
    assert!(!exported.contains("xxxxxxxxxx"), "{exported}");
    assert!(matches!(
        engine.remove_queued(session.id, blocked.message_id).await,
        Err(ChatError::NotQueued)
    ));
    assert!(requests.try_recv().is_err(), "removal does not resume");
    assert_eq!(removed.runs.len(), 1);
    assert!(matches!(
        engine
            .remove_queued(session.id, removed.runs[0].input_id)
            .await,
        Err(ChatError::NotQueued)
    ));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn withdrawing_every_queued_input_leaves_none_of_their_text_in_the_export() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open_with_config(
        &database.0,
        backend,
        &Handle::current(),
        EngineConfig {
            context_budget_bytes: Some(256),
            response_limit_bytes: 1024,
            ..EngineConfig::default()
        },
    )
    .await
    .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create");

    let blocked = engine
        .submit(session.id, "x".repeat(300), InputMode::Queue, model())
        .await
        .expect("accept oversized input");
    wait_for(&events, |session| session.paused).await;
    let waiting = engine
        .submit(
            session.id,
            "second-secret-draft".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue behind the blocked input");
    engine
        .pin(
            session.id,
            waiting.message_id,
            "pinned-secret-draft".to_owned(),
        )
        .await
        .expect("pin the waiting input");
    let titled = engine
        .remove_queued(session.id, blocked.message_id)
        .await
        .expect("withdraw the blocked input");
    let emptied = engine
        .remove_queued(session.id, waiting.message_id)
        .await
        .expect("withdraw the waiting input");

    assert_eq!(titled.title, "second-secret-draft");
    assert_eq!(emptied.title, "New conversation");
    assert!(emptied.messages.is_empty());
    assert!(
        emptied.working_state.is_empty(),
        "a pin goes with its withdrawn source"
    );
    assert!(requests.try_recv().is_err(), "nothing was sent");
    let exported = engine.export_session(session.id).await.expect("export");
    assert!(!exported.contains("secret-draft"), "{exported}");
    assert!(!exported.contains("xxxxxxxxxx"), "{exported}");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn registered_account_binding_survives_queued_restart() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let session = engine
        .create_session("Bound account".to_owned())
        .await
        .expect("create");
    let selection = ModelSelection {
        provider: Provider::ChatGpt,
        model: "account-model".to_owned(),
        account_id: Some("registration-original".to_owned()),
        display_name: Some("Account model display name".to_owned()),
    };
    engine
        .submit(
            session.id,
            "Account-bound request".to_owned(),
            InputMode::Queue,
            selection.clone(),
        )
        .await
        .expect("commit bound queued request");
    assert_eq!(next_attempt(&requests).await.request.selection, selection);
    engine.shutdown().await.expect("shutdown first worker");

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen");
    let recovered = reopened
        .session(session.id)
        .await
        .expect("load account-bound pending request");
    assert_eq!(recovered.pending[0].selection, selection);
    assert!(requests.try_recv().is_err());
    reopened
        .resume(session.id)
        .await
        .expect("resume exact accepted binding");
    let attempt = next_attempt(&requests).await;
    assert_eq!(
        attempt.request.selection.account_id.as_deref(),
        Some("registration-original")
    );
    assert_eq!(attempt.request.selection, selection);
    reopened.shutdown().await.expect("shutdown");
}

#[test]
fn account_binding_defaults_allow_existing_selection_json() {
    let legacy: ModelSelection =
        serde_json::from_str(r#"{"provider":"ChatGpt","model":"legacy-model"}"#)
            .expect("read selections written before account binding");
    assert_eq!(legacy.account_id, None);
    assert_eq!(legacy.display_name, None);
    assert!(
        serde_json::to_value(&legacy)
            .expect("serialize legacy selection")
            .get("display_name")
            .is_none()
    );
    let bound = ModelSelection {
        account_id: Some("registration-a".to_owned()),
        display_name: Some("Legacy model label".to_owned()),
        ..legacy
    };
    let encoded = serde_json::to_string(&bound).expect("serialize account binding");
    let decoded: ModelSelection =
        serde_json::from_str(&encoded).expect("deserialize account binding");

    assert_eq!(decoded, bound);
}

#[tokio::test]
async fn summaries_count_messages_whatever_the_title_says() {
    let database = TestDb::new();
    let (backend, _requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let untouched = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create untouched");
    let written = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create written");
    engine
        .submit(written.id, "Hello".to_owned(), InputMode::Queue, model())
        .await
        .expect("accept input");

    engine
        .rename_session(written.id, "New conversation".to_owned())
        .await
        .expect("rename to the placeholder");
    let summaries = engine.list_sessions().await.expect("list");
    let listed = |id| {
        summaries
            .iter()
            .find(|summary| summary.id == id)
            .expect("listed")
            .clone()
    };

    assert_eq!(listed(written.id).title, "New conversation");
    assert_eq!(
        listed(written.id).message_count,
        2,
        "the input and the reply it started"
    );
    assert_eq!(listed(untouched.id).message_count, 0);
}

#[tokio::test]
async fn first_accepted_input_titles_default_sessions_with_a_unicode_character_bound() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let first_line = "Ж".repeat(61);
    let text = format!("\n \n  {first_line}  \nAnother line");

    for original_title in ["", "New conversation", "My explicit title"] {
        let session = engine
            .create_session(original_title.to_owned())
            .await
            .expect("create");
        engine
            .submit(session.id, text.clone(), InputMode::Queue, model())
            .await
            .expect("accept title source");
        let saved = engine
            .session(session.id)
            .await
            .expect("load committed title");
        let expected = if original_title == "My explicit title" {
            original_title.to_owned()
        } else {
            "Ж".repeat(60)
        };
        assert_eq!(saved.title, expected);
        assert_eq!(
            saved.messages[0].content, text,
            "title generation must not rewrite accepted input"
        );
        let summary = engine
            .list_sessions()
            .await
            .expect("list")
            .into_iter()
            .find(|summary| summary.id == session.id)
            .expect("saved conversation is listed");
        assert_eq!(summary.title, expected);

        engine
            .submit(
                session.id,
                "Later title candidate".to_owned(),
                InputMode::Queue,
                model(),
            )
            .await
            .expect("accept subsequent input");
        assert_eq!(
            engine
                .session(session.id)
                .await
                .expect("load subsequent turn")
                .title,
            expected,
            "later inputs must not rename history"
        );
    }

    while let Ok(attempt) = requests.try_recv() {
        assert_eq!(
            attempt.request.purpose,
            RequestPurpose::Reply,
            "title generation requires no provider work"
        );
    }
    engine.shutdown().await.expect("shutdown");
}

/// The durable row, journal length, and unprojected journal rows at one instant, used
/// to emulate a process crash. A clean shutdown's commit deletes the deltas it
/// absorbs, so restoring puts them back.
struct CrashPoint {
    columns: (String, i64, String, bool, i64, i64),
    last_sequence: i64,
    unprojected: Vec<(i64, String)>,
}

impl CrashPoint {
    fn capture(database: &TestDb, id: SessionId) -> Self {
        let connection = rusqlite::Connection::open(&database.0).expect("inspect storage");
        let columns = connection
            .query_row(
                "SELECT snapshot, updated_at_ms, title, paused, pending_count, projected_sequence
                 FROM sessions JOIN snapshots ON snapshots.session_id = sessions.id
                 WHERE id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("capture session row");
        let last_sequence = connection
            .query_row("SELECT MAX(sequence) FROM events", [], |row| row.get(0))
            .expect("capture journal length");
        let unprojected = connection
            .prepare("SELECT sequence, payload FROM events WHERE session_id = ?1 AND sequence > ?2")
            .expect("prepare journal query")
            .query_map(rusqlite::params![id.to_string(), columns.5], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("query journal")
            .collect::<Result<_, _>>()
            .expect("capture unprojected rows");

        Self {
            columns,
            last_sequence,
            unprojected,
        }
    }

    /// Discards what a clean shutdown wrote after the capture, as if the process died.
    fn restore(self, database: &TestDb, id: SessionId) {
        let connection = rusqlite::Connection::open(&database.0).expect("restore storage");
        let (snapshot, updated_at_ms, title, paused, pending_count, projected_sequence) =
            self.columns;
        connection
            .execute(
                "UPDATE sessions SET updated_at_ms = ?2, title = ?3, paused = ?4,
                 pending_count = ?5, projected_sequence = ?6 WHERE id = ?1",
                rusqlite::params![
                    id.to_string(),
                    updated_at_ms,
                    title,
                    paused,
                    pending_count,
                    projected_sequence
                ],
            )
            .expect("restore session row");
        connection
            .execute(
                "UPDATE snapshots SET snapshot = ?2 WHERE session_id = ?1",
                rusqlite::params![id.to_string(), snapshot],
            )
            .expect("restore snapshot");
        connection
            .execute(
                "DELETE FROM events WHERE sequence > ?1",
                [self.last_sequence],
            )
            .expect("drop journal rows written after the crash point");

        for (sequence, payload) in self.unprojected {
            connection
                .execute(
                    "INSERT OR IGNORE INTO events (sequence, session_id, payload)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![sequence, id.to_string(), payload],
                )
                .expect("restore unprojected rows");
        }
    }
}

/// The assistant reply text stored in the snapshot itself, without journal replay.
fn snapshot_reply(database: &TestDb, id: SessionId) -> String {
    let connection = rusqlite::Connection::open(&database.0).expect("inspect storage");
    let snapshot: String = connection
        .query_row(
            "SELECT snapshot FROM snapshots WHERE session_id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .expect("read snapshot");
    let snapshot: SessionSnapshot = serde_json::from_str(&snapshot).expect("decode snapshot");

    snapshot
        .messages
        .into_iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .expect("snapshot has an assistant reply")
        .content
}

/// Journal rows the snapshot does not yet reflect, in replay order.
fn unprojected_journal(database: &TestDb, id: SessionId) -> Vec<serde_json::Value> {
    let connection = rusqlite::Connection::open(&database.0).expect("inspect storage");
    let mut statement = connection
        .prepare(
            "SELECT payload FROM events WHERE session_id = ?1 AND sequence >
             (SELECT projected_sequence FROM sessions WHERE id = ?1) ORDER BY sequence",
        )
        .expect("prepare journal query");

    statement
        .query_map([id.to_string()], |row| row.get::<_, String>(0))
        .expect("query journal")
        .map(|payload| serde_json::from_str(&payload.expect("read payload")).expect("JSON"))
        .collect()
}

async fn stream_text(
    attempt: &Attempt,
    events: &Receiver<EngineEvent>,
    text: &str,
    expected: &str,
) {
    attempt
        .output
        .send(Ok(StreamEvent::TextDelta(text.to_owned())))
        .await
        .expect("stream accepts text");
    wait_for(events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == expected)
    })
    .await;
}

#[tokio::test]
async fn shutdown_saves_the_partial_reply_and_reopens_paused_without_retrying() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Shutdown fixture".to_owned())
        .await
        .expect("create");
    let input = engine
        .submit(
            session.id,
            "Explain tides".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let attempt = next_attempt(&requests).await;

    stream_text(&attempt, &events, "Tides", "Tides").await;
    stream_text(&attempt, &events, " come from", "Tides come from").await;
    assert_eq!(snapshot_reply(&database, session.id), "");

    engine.shutdown().await.expect("shutdown mid-reply");

    assert_stream_dropped(&attempt).await;
    assert_eq!(snapshot_reply(&database, session.id), "Tides come from");
    assert!(unprojected_journal(&database, session.id).is_empty());

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen");
    let saved = reopened.session(session.id).await.expect("load session");

    assert!(saved.paused);
    assert_eq!(saved.pending.len(), 1);
    assert_eq!(saved.pending[0].message_id, input.message_id);
    assert_eq!(saved.runs[0].status, RunStatus::Stopped);
    assert_eq!(saved.messages[1].status, MessageStatus::Interrupted);
    assert_eq!(saved.messages[1].content, "Tides come from");
    assert_no_attempt(&requests, "reopening must wait for Resume").await;

    reopened.shutdown().await.expect("shutdown reopened engine");
}

#[tokio::test]
async fn streaming_checkpoints_journal_increments_and_replay_once_after_a_crash() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Delta fixture".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Stream".to_owned(), InputMode::Queue, model())
        .await
        .expect("submit");
    let attempt = next_attempt(&requests).await;

    stream_text(&attempt, &events, "Hello", "Hello").await;
    // Export checkpoints the active run first, so it is a deterministic checkpoint trigger.
    engine.export_session(session.id).await.expect("checkpoint");
    stream_text(&attempt, &events, " world", "Hello world").await;
    engine.export_session(session.id).await.expect("checkpoint");

    assert_eq!(
        snapshot_reply(&database, session.id),
        "",
        "checkpoints do not rewrite the snapshot"
    );
    let journal = unprojected_journal(&database, session.id);
    let texts: Vec<&str> = journal
        .iter()
        .map(|delta| {
            assert_eq!(delta["kind"], "output_delta");
            delta["text"].as_str().expect("delta text")
        })
        .collect();
    assert_eq!(
        texts,
        ["Hello", " world"],
        "each checkpoint journals only new text"
    );

    let crash = CrashPoint::capture(&database, session.id);
    engine.shutdown().await.expect("release first worker");
    crash.restore(&database, session.id);

    for _ in 0..2 {
        let reopened = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
            .await
            .expect("reopen");
        let recovered = reopened.session(session.id).await.expect("recover");
        reopened.shutdown().await.expect("shutdown reopened");

        assert_eq!(recovered.messages[1].content, "Hello world");
        assert_eq!(recovered.messages[1].status, MessageStatus::Interrupted);
        assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
        assert!(recovered.paused);
        assert!(
            unprojected_journal(&database, session.id).is_empty(),
            "recovery's snapshot absorbs the replayed deltas"
        );
    }

    assert_eq!(snapshot_reply(&database, session.id), "Hello world");
    assert!(
        requests.try_recv().is_err(),
        "recovery starts no provider work"
    );
}

#[tokio::test]
async fn full_snapshot_while_streaming_absorbs_deltas_without_duplicate_replay() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Absorption fixture".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "First".to_owned(), InputMode::Queue, model())
        .await
        .expect("submit");
    let attempt = next_attempt(&requests).await;

    stream_text(&attempt, &events, "A", "A").await;
    engine.export_session(session.id).await.expect("checkpoint");
    assert_eq!(unprojected_journal(&database, session.id).len(), 1);

    engine
        .submit(session.id, "Queued".to_owned(), InputMode::Queue, model())
        .await
        .expect("accept a follow-up mid-stream");
    assert_eq!(snapshot_reply(&database, session.id), "A");
    assert!(
        unprojected_journal(&database, session.id).is_empty(),
        "the acceptance snapshot absorbs the earlier delta"
    );
    let deltas: i64 = rusqlite::Connection::open(&database.0)
        .expect("inspect storage")
        .query_row(
            "SELECT COUNT(*) FROM events WHERE json_extract(payload, '$.kind') = 'output_delta'",
            [],
            |row| row.get(0),
        )
        .expect("count deltas");
    assert_eq!(deltas, 0, "the absorbed delta is deleted");

    stream_text(&attempt, &events, "B", "AB").await;
    engine.export_session(session.id).await.expect("checkpoint");
    let journal = unprojected_journal(&database, session.id);
    assert_eq!(journal.len(), 1);
    assert_eq!(
        journal[0]["text"], "B",
        "absorbed text is not journaled again"
    );

    let crash = CrashPoint::capture(&database, session.id);
    engine.shutdown().await.expect("release first worker");
    crash.restore(&database, session.id);
    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen");
    let recovered = reopened.session(session.id).await.expect("recover");
    reopened.shutdown().await.expect("shutdown");

    assert_eq!(recovered.messages[1].content, "AB");
    assert_eq!(recovered.pending.len(), 2);
    assert_eq!(recovered.messages[2].content, "Queued");
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn failures_keep_their_category_and_mention_partial_output_only_when_present() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Typed failures".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Question".to_owned(), InputMode::Queue, model())
        .await
        .expect("submit");

    let empty = next_attempt(&requests).await;
    empty
        .output
        .send(Err(BackendError::new(
            FailureKind::UsageLimit,
            "The provider's usage or rate limit was reached.",
        )
        .retryable()
        .with_http_status(429)
        .with_provider_code("subscription_sharing_usage_limit_exceeded")))
        .await
        .expect("fail before any text");
    let failed = wait_for(&events, |session| session.last_failure.is_some()).await;
    let run = failed.runs.last().expect("failed run");
    let failure = run.failure.expect("run keeps its failure");
    assert_eq!(failure.kind, FailureKind::UsageLimit);
    assert!(failure.retryable);
    assert_eq!(failure.diagnostic.http_status, Some(429));
    assert_eq!(failed.last_failure, Some(failure));
    assert_eq!(
        run.error.as_deref(),
        Some("The provider's usage or rate limit was reached."),
        "no partial reply exists, so none is claimed"
    );

    engine.resume(session.id).await.expect("retry");
    let partial = next_attempt(&requests).await;
    stream_text(&partial, &events, "Half", "Half").await;
    partial.output.close();
    let failed = wait_for(&events, |session| {
        session.runs.len() == 2 && session.last_failure.is_some()
    })
    .await;
    let run = failed.runs.last().expect("second run");
    assert_eq!(
        run.failure.expect("typed EOF").kind,
        FailureKind::IncompleteResponse
    );
    assert_eq!(
        run.error.as_deref(),
        Some("The provider stream ended without a completion event. The partial reply was saved.")
    );

    let exported = engine.export_session(session.id).await.expect("export");
    let exported: serde_json::Value = serde_json::from_str(&exported).expect("JSON");
    assert_eq!(
        exported["session"]["runs"][0]["failure"]["kind"],
        "UsageLimit"
    );
    assert_eq!(
        exported["session"]["runs"][0]["failure"]["diagnostic"]["provider_code"],
        "SubscriptionSharingUsageLimitExceeded"
    );
    assert!(
        exported["journal"]
            .as_array()
            .expect("journal")
            .iter()
            .any(|event| event["failure"]["kind"] == "IncompleteResponse")
    );

    engine
        .resume(session.id)
        .await
        .expect("resume clears the failure");
    let recovered = engine.session(session.id).await.expect("load");
    assert_eq!(recovered.last_failure, None);
    assert_eq!(recovered.last_error, None);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn pin_updates_and_unpin_removes_legacy_duplicates_while_retired_corrections_load_unsent() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Unpin fixture".into())
        .await
        .expect("create");
    let source = engine
        .submit(
            session.id,
            "Keep the original correction".into(),
            InputMode::Steer,
            model(),
        )
        .await
        .expect("submit the instruction a retired correction came from");
    complete(&next_attempt(&requests).await, "Original answer").await;
    let completed = wait_for(&events, |session| session.pending.is_empty()).await;
    assert!(
        completed.working_state.is_empty(),
        "steering never writes working state"
    );
    let correction = WorkingState {
        kind: WorkingStateKind::Correction,
        source_message_id: source.message_id,
        content: "Keep the original correction".into(),
    };

    let pinned = engine
        .pin(session.id, source.message_id, "Initial pin summary".into())
        .await
        .expect("pin");
    let repeated = engine
        .pin(session.id, source.message_id, "Initial pin summary".into())
        .await
        .expect("repeat pin");
    let updated = engine
        .pin(session.id, source.message_id, "Revised pin summary".into())
        .await
        .expect("update pin");

    assert_eq!(
        pinned, repeated,
        "repeating a pin must not duplicate working state"
    );
    assert_eq!(updated.working_state.len(), 1);
    assert_eq!(updated.working_state[0].content, "Revised pin summary");
    assert_eq!(updated.messages, completed.messages);

    let with_other_pin = engine
        .pin(
            session.id,
            completed.messages[1].id,
            "Other source fact".into(),
        )
        .await
        .expect("pin a different source");
    let other_pin = with_other_pin.working_state[1].clone();

    engine
        .submit(
            session.id,
            "Queued follow-up".into(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue follow-up");
    next_attempt(&requests).await;
    engine.stop(session.id).await.expect("pause the follow-up");
    let before = engine
        .session(session.id)
        .await
        .expect("capture retained history");
    engine
        .shutdown()
        .await
        .expect("close before legacy fixture edit");

    {
        let connection = rusqlite::Connection::open(&database.0).expect("open fixture only");
        let mut legacy = before.clone();
        // A retired Correction record shares its source with the pin, as old builds wrote it.
        legacy.working_state.insert(0, correction.clone());
        let mut duplicate = legacy.working_state[1].clone();
        duplicate.content = "Legacy duplicate pin summary".into();
        legacy.working_state.extend([duplicate.clone(), duplicate]);
        connection
            .execute(
                "UPDATE snapshots SET snapshot = ?2 WHERE session_id = ?1",
                rusqlite::params![
                    session.id.to_string(),
                    serde_json::to_string(&legacy).expect("fixture JSON")
                ],
            )
            .expect("seed legacy duplicate pins");
    }

    let reopened = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("reopen legacy pins");
    let unpinned = reopened
        .unpin(session.id, source.message_id)
        .await
        .expect("remove every pin for the source");
    let exported: serde_json::Value = serde_json::from_str(
        &reopened
            .export_session(session.id)
            .await
            .expect("export unpin"),
    )
    .expect("export JSON");

    assert_eq!(
        unpinned.working_state,
        vec![correction.clone(), other_pin.clone()]
    );
    assert_eq!(
        unpinned.messages, before.messages,
        "unpin never deletes or rewrites the original conversation"
    );
    assert_eq!(unpinned.pending, before.pending);
    assert_eq!(unpinned.runs, before.runs);
    assert!(unpinned.paused, "unpin does not resume queued work");
    assert!(
        requests.try_recv().is_err(),
        "unpin must not start inference"
    );
    let journal = exported["journal"].as_array().expect("journal");
    assert_eq!(
        journal
            .iter()
            .filter(|event| event["kind"] == "pinned")
            .count(),
        3,
        "identical repeated pins do not journal another mutation"
    );
    assert_eq!(journal.last().expect("unpin event")["kind"], "unpinned");
    assert_eq!(
        journal.last().expect("unpin event")["source_message_id"],
        source.message_id.to_string()
    );

    let repeated = reopened
        .unpin(session.id, source.message_id)
        .await
        .expect("repeat unpin");
    let repeated_export: serde_json::Value = serde_json::from_str(
        &reopened
            .export_session(session.id)
            .await
            .expect("export repeated unpin"),
    )
    .expect("export JSON");
    assert_eq!(repeated, unpinned);
    assert_eq!(
        repeated_export["journal"], exported["journal"],
        "unpin is a no-op after the pin is gone"
    );
    reopened.shutdown().await.expect("close unpinned session");

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen committed unpin");
    let retained = reopened
        .session(session.id)
        .await
        .expect("load durable result");
    assert_eq!(retained.working_state, vec![correction, other_pin]);
    assert_eq!(retained.messages, before.messages);
    assert!(
        requests.try_recv().is_err(),
        "restart must not resume the queue"
    );

    reopened
        .resume(session.id)
        .await
        .expect("explicitly resume follow-up");
    let next = next_attempt(&requests).await;
    assert!(
        next.request
            .messages
            .iter()
            .any(|message| message.role == Role::User
                && message.content == "Keep the original correction")
    );
    assert!(
        !next
            .request
            .messages
            .iter()
            .any(|message| message.role == Role::System && message.content.contains("Correction [")),
        "retired corrections are stored but never sent as working state"
    );
    assert_eq!(
        next.request
            .messages
            .iter()
            .filter(|message| message.content == "Keep the original correction")
            .count(),
        1,
        "the instruction stays in history once, as an ordinary user message"
    );
    assert!(next.request.messages.iter().any(
        |message| message.role == Role::System && message.content.contains("Other source fact")
    ));
    assert!(
        !next
            .request
            .messages
            .iter()
            .any(|message| message.content.contains("pin summary"))
    );
    reopened.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unpin_during_streaming_absorbs_partial_output_without_replaying_it_twice() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Streaming unpin".into())
        .await
        .expect("create");
    let source = engine
        .submit(
            session.id,
            "Retained original request".into(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let attempt = next_attempt(&requests).await;
    engine
        .pin(
            session.id,
            source.message_id,
            "Temporary protected fact".into(),
        )
        .await
        .expect("pin while streaming");
    stream_text(&attempt, &events, "A", "A").await;
    engine
        .export_session(session.id)
        .await
        .expect("checkpoint A");
    assert_eq!(unprojected_journal(&database, session.id).len(), 1);

    let unpinned = engine
        .unpin(session.id, source.message_id)
        .await
        .expect("unpin while streaming");

    assert!(unpinned.working_state.is_empty());
    assert_eq!(
        unpinned.runs[0].status,
        RunStatus::Running,
        "unpin must not interrupt the active run"
    );
    assert!(!attempt.output.is_closed());
    assert_eq!(snapshot_reply(&database, session.id), "A");
    assert!(
        unprojected_journal(&database, session.id).is_empty(),
        "unpin snapshot absorbs the earlier delta"
    );

    stream_text(&attempt, &events, "B", "AB").await;
    engine
        .export_session(session.id)
        .await
        .expect("checkpoint B");
    let journal = unprojected_journal(&database, session.id);
    assert_eq!(journal.len(), 1);
    assert_eq!(
        journal[0]["text"], "B",
        "only text after unpin is journaled again"
    );
    let crash = CrashPoint::capture(&database, session.id);
    engine.shutdown().await.expect("release first worker");
    crash.restore(&database, session.id);

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("recover fixture");
    let recovered = reopened
        .session(session.id)
        .await
        .expect("load recovered session");

    assert!(recovered.working_state.is_empty());
    assert_eq!(recovered.messages[0].id, source.message_id);
    assert_eq!(recovered.messages[0].content, "Retained original request");
    assert_eq!(recovered.messages[1].content, "AB");
    assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
    assert!(requests.try_recv().is_err());
    reopened.shutdown().await.expect("shutdown");
}

fn transcript(attempt: &Attempt) -> Vec<(Role, String)> {
    attempt
        .request
        .messages
        .iter()
        .map(|message| (message.role, message.content.clone()))
        .collect()
}

fn user(text: &str) -> (Role, String) {
    (Role::User, text.to_owned())
}

#[tokio::test]
async fn steering_mid_stream_keeps_the_marked_partial_and_puts_the_steer_last() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Steer fixture".to_owned())
        .await
        .expect("create");
    engine
        .submit(
            session.id,
            "Explain tides".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let old = next_attempt(&requests).await;
    old.output
        .send(Ok(StreamEvent::TextDelta("Tides come from".to_owned())))
        .await
        .expect("partial");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == "Tides come from")
    })
    .await;

    engine
        .submit(
            session.id,
            "Only the moon part".to_owned(),
            InputMode::Steer,
            model(),
        )
        .await
        .expect("steer");
    let steered = next_attempt(&requests).await;
    let messages = transcript(&steered);
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[0], user("Explain tides"));
    assert_eq!(messages[1].0, Role::Assistant);
    assert!(
        messages[1]
            .1
            .starts_with("Tides come from\n\n[Halfstep note:")
    );
    assert!(messages[1].1.contains("incomplete"));
    assert_eq!(messages[2], user("Only the moon part"));
    assert!(
        steered
            .request
            .messages
            .iter()
            .all(|message| message.role != Role::System),
        "a redirect is not a continuation of the partial"
    );

    assert_stream_dropped(&old).await;
    complete(&steered, "The moon pulls the ocean.").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert_eq!(finished.messages[1].content, "Tides come from");
    assert_eq!(finished.messages[1].status, MessageStatus::Interrupted);
    assert_eq!(finished.runs[0].status, RunStatus::Stopped);
    assert_eq!(finished.runs[1].status, RunStatus::Complete);
    assert_eq!(
        finished.runs[1].inputs(),
        &[finished.messages[0].id, finished.messages[2].id]
    );
    assert!(!finished.paused);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn three_steers_in_a_row_get_one_reply_without_empty_assistant_turns() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let session = engine
        .create_session("Burst fixture".to_owned())
        .await
        .expect("create");

    let mut attempts = Vec::new();

    for text in ["msg1", "msg2", "msg3"] {
        engine
            .submit(session.id, text.to_owned(), InputMode::Steer, model())
            .await
            .expect("steer");
        attempts.push(next_attempt(&requests).await);
    }

    assert_eq!(
        transcript(&attempts[2]),
        vec![user("msg1"), user("msg2"), user("msg3")],
        "empty stopped attempts are left out"
    );

    let current = engine.session(session.id).await.expect("load");
    let last = current.runs.last().expect("final run");
    assert_eq!(current.runs.len(), 3);
    assert_eq!(last.inputs().len(), 3);
    assert_eq!(
        current
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Stopped)
            .count(),
        2
    );

    // Reopening proves the stored batch alone determines the next request.
    engine.shutdown().await.expect("release worker");
    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen");
    let events_after = reopened.subscribe().await.expect("subscribe");
    reopened.resume(session.id).await.expect("resume");
    let attempt = next_attempt(&requests).await;
    assert_eq!(
        transcript(&attempt),
        vec![user("msg1"), user("msg2"), user("msg3")],
        "the batch is retried whole, with no continuation note for an empty attempt"
    );
    complete(&attempt, "One reply").await;
    let finished = wait_for(&events_after, |session| session.pending.is_empty()).await;
    assert_eq!(
        finished
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant && !message.content.is_empty())
            .count(),
        1
    );
    reopened.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn steering_after_a_completed_answer_is_an_ordinary_send() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Idle steer".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "First".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    complete(&next_attempt(&requests).await, "First answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;

    engine
        .submit(session.id, "Second".to_owned(), InputMode::Steer, model())
        .await
        .expect("idle steer");
    let attempt = next_attempt(&requests).await;
    assert_eq!(
        transcript(&attempt),
        vec![
            user("First"),
            (Role::Assistant, "First answer".to_owned()),
            user("Second")
        ]
    );
    complete(&attempt, "Second answer").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert!(
        finished
            .runs
            .iter()
            .all(|run| run.status == RunStatus::Complete)
    );

    let export: serde_json::Value =
        serde_json::from_str(&engine.export_session(session.id).await.expect("export"))
            .expect("export JSON");
    let kinds = export["journal"]
        .as_array()
        .expect("journal")
        .iter()
        .filter_map(|event| event["kind"].as_str())
        .collect::<Vec<_>>();
    assert!(
        !kinds.contains(&"paused") && !kinds.contains(&"steered"),
        "an idle steer journals no pause: {kinds:?}"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn queued_messages_each_get_their_own_reply_in_order() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Queue order".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let running = next_attempt(&requests).await;

    for text in ["Queued one", "Queued two"] {
        engine
            .submit(session.id, text.to_owned(), InputMode::Queue, model())
            .await
            .expect("queue");
    }
    complete(&running, "Running answer").await;
    let first = next_attempt(&requests).await;
    assert_eq!(
        transcript(&first).last(),
        Some(&user("Queued one")),
        "queued inputs are not coalesced"
    );
    complete(&first, "Answer one").await;
    let second = next_attempt(&requests).await;
    assert_eq!(
        transcript(&second),
        vec![
            user("Running"),
            (Role::Assistant, "Running answer".to_owned()),
            user("Queued one"),
            (Role::Assistant, "Answer one".to_owned()),
            user("Queued two"),
        ]
    );
    let running = engine.session(session.id).await.expect("load");
    assert_eq!(
        shown(&running),
        vec![
            user("Running"),
            reply("Running answer"),
            user("Queued one"),
            reply("Answer one"),
            user("Queued two"),
            reply(""),
        ],
        "each message sits directly above its own reply"
    );
    complete(&second, "Answer two").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert_eq!(finished.runs.len(), 3);
    assert!(finished.runs.iter().all(|run| run.inputs().len() == 1));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn steer_now_batches_a_queued_message_with_the_running_inputs() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Steer now".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let running = next_attempt(&requests).await;
    let promoted = engine
        .submit(
            session.id,
            "Promote me".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue");
    engine
        .submit(
            session.id,
            "Stay queued".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue");

    engine
        .steer_now(session.id, promoted.message_id)
        .await
        .expect("steer now");
    let steered = next_attempt(&requests).await;

    assert_stream_dropped(&running).await;
    assert_ne!(running.request.run_id, steered.request.run_id);
    assert_eq!(
        transcript(&steered),
        vec![user("Running"), user("Promote me")],
        "the empty stopped attempt is omitted and later queue entries wait"
    );
    let again = engine
        .steer_now(session.id, promoted.message_id)
        .await
        .expect("steering an input already being answered is a no-op");
    assert_eq!(again.runs.len(), 2);
    assert!(requests.try_recv().is_err());

    complete(&steered, "Combined answer").await;
    let last = next_attempt(&requests).await;
    assert_eq!(transcript(&last).last(), Some(&user("Stay queued")));
    complete(&last, "Last answer").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    assert_eq!(finished.runs.len(), 3);
    assert!(matches!(
        engine.steer_now(session.id, promoted.message_id).await,
        Err(ChatError::NotQueued)
    ));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resume_after_stop_reruns_the_whole_steered_batch() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Resume batch".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Part one".to_owned(), InputMode::Steer, model())
        .await
        .expect("send");
    let _ = next_attempt(&requests).await;
    engine
        .submit(session.id, "Part two".to_owned(), InputMode::Steer, model())
        .await
        .expect("steer");
    let batched = next_attempt(&requests).await;
    batched
        .output
        .send(Ok(StreamEvent::TextDelta("Half".to_owned())))
        .await
        .expect("partial");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == "Half")
    })
    .await;
    engine.stop(session.id).await.expect("stop");

    engine.resume(session.id).await.expect("resume");
    let retry = next_attempt(&requests).await;
    let messages = transcript(&retry);
    assert_eq!(
        &messages[..3],
        &[
            user("Part one"),
            user("Part two"),
            (Role::Assistant, "Half".to_owned())
        ]
    );
    assert_eq!(messages[3].0, Role::System, "{messages:?}");
    assert_eq!(messages.len(), 4, "{messages:?}");
    complete(&retry, " done").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    engine.shutdown().await.expect("shutdown");
}

#[test]
fn journaled_mode_names_from_older_builds_still_deserialize() {
    for (stored, expected) in [
        ("\"FollowUp\"", InputMode::Queue),
        ("\"Correction\"", InputMode::Steer),
        ("\"Queue\"", InputMode::Queue),
        ("\"Steer\"", InputMode::Steer),
    ] {
        let mode: InputMode = serde_json::from_str(stored).expect("known mode name");

        assert_eq!(mode, expected, "{stored}");
    }

    assert_eq!(
        serde_json::to_string(&InputMode::Queue).expect("serialize"),
        "\"Queue\""
    );
}

#[tokio::test]
async fn single_input_runs_from_before_batching_build_the_same_context() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Legacy runs".to_owned())
        .await
        .expect("create");

    for (text, answer) in [("One", "Answer one"), ("Two", "Answer two")] {
        engine
            .submit(session.id, text.to_owned(), InputMode::Queue, model())
            .await
            .expect("send");
        complete(&next_attempt(&requests).await, answer).await;
        wait_for(&events, |session| session.pending.is_empty()).await;
    }
    let mut legacy = engine.session(session.id).await.expect("load");
    engine.shutdown().await.expect("release worker");

    for run in &mut legacy.runs {
        run.input_ids.clear();
    }
    let stored = serde_json::to_string(&legacy).expect("fixture JSON");
    assert!(
        !stored.contains("input_ids"),
        "older snapshots lack the field"
    );
    rusqlite::Connection::open(&database.0)
        .expect("open fixture only")
        .execute(
            "UPDATE snapshots SET snapshot = ?2 WHERE session_id = ?1",
            rusqlite::params![session.id.to_string(), stored],
        )
        .expect("seed single-input runs");

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("reopen");
    let loaded = reopened.session(session.id).await.expect("load legacy");
    assert_eq!(loaded.runs[0].inputs(), &[loaded.runs[0].input_id]);
    reopened
        .submit(session.id, "Three".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let attempt = next_attempt(&requests).await;
    assert_eq!(
        transcript(&attempt),
        vec![
            user("One"),
            (Role::Assistant, "Answer one".to_owned()),
            user("Two"),
            (Role::Assistant, "Answer two".to_owned()),
            user("Three"),
        ]
    );
    reopened.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn editing_a_queued_input_keeps_its_place_and_sends_the_new_text() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Edit queued".to_owned())
        .await
        .expect("create");
    let running = engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let attempt = next_attempt(&requests).await;
    let first = engine
        .submit(
            session.id,
            "Frist queued".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue");
    let second = engine
        .submit(
            session.id,
            "Second queued".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue");

    let edited = engine
        .edit_pending(session.id, first.message_id, "First queued".to_owned())
        .await
        .expect("edit before it is sent");
    assert_eq!(
        edited
            .pending
            .iter()
            .map(|pending| pending.message_id)
            .collect::<Vec<_>>(),
        vec![running.message_id, first.message_id, second.message_id],
        "editing keeps the queue order"
    );
    assert!(matches!(
        engine
            .edit_pending(session.id, second.message_id, "  ".to_owned())
            .await,
        Err(ChatError::EmptyInput)
    ));
    assert!(matches!(
        engine
            .edit_pending(session.id, running.message_id, "Rewrite history".to_owned())
            .await,
        Err(ChatError::AlreadySent)
    ));

    complete(&attempt, "Running answer").await;
    let next = next_attempt(&requests).await;
    assert_eq!(transcript(&next).last(), Some(&user("First queued")));
    assert!(
        transcript(&next)
            .iter()
            .all(|(_, content)| content != "Frist queued")
    );
    assert!(matches!(
        engine
            .edit_pending(session.id, first.message_id, "Too late".to_owned())
            .await,
        Err(ChatError::AlreadySent)
    ));
    let unchanged = engine.session(session.id).await.expect("load");
    assert!(
        unchanged
            .messages
            .iter()
            .any(|message| message.id == first.message_id && message.content == "First queued")
    );

    complete(&next, "First answer").await;
    let last = next_attempt(&requests).await;
    assert_eq!(transcript(&last).last(), Some(&user("Second queued")));
    complete(&last, "Second answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;

    let export: serde_json::Value =
        serde_json::from_str(&engine.export_session(session.id).await.expect("export"))
            .expect("export JSON");
    let edits = export["journal"]
        .as_array()
        .expect("journal")
        .iter()
        .filter(|event| event["kind"] == "edited")
        .collect::<Vec<_>>();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["content"], "First queued");
    engine.shutdown().await.expect("shutdown");
}

/// What the transcript shows, in order: everything except inputs still waiting in
/// the queue, which the app shows in its pending tray instead.
fn shown(session: &SessionSnapshot) -> Vec<(Role, String)> {
    session
        .messages
        .iter()
        .filter(|message| {
            let started = session
                .runs
                .iter()
                .any(|run| run.inputs().contains(&message.id));

            started
                || !session
                    .pending
                    .iter()
                    .any(|pending| pending.message_id == message.id)
        })
        .map(|message| (message.role, message.content.clone()))
        .collect()
}

fn reply(text: &str) -> (Role, String) {
    (Role::Assistant, text.to_owned())
}

async fn fail(attempt: &Attempt) {
    attempt
        .output
        .send(Err(BackendError::new(
            FailureKind::ModelUnavailable,
            "model is unavailable",
        )))
        .await
        .expect("active stream accepts failure");
}

/// Fails if an attempt arrives within a short wait.
async fn assert_no_attempt(requests: &Receiver<Attempt>, why: &str) {
    let attempt = tokio::time::timeout(Duration::from_millis(200), requests.recv()).await;

    assert!(attempt.is_err(), "{why}");
}

#[tokio::test]
async fn a_held_queued_input_waits_while_earlier_ones_still_run() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Hold".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let running = next_attempt(&requests).await;
    engine
        .submit(session.id, "Earlier".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");
    let held = engine
        .submit(session.id, "Held".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");

    engine
        .hold_pending(session.id, held.message_id)
        .await
        .expect("hold while editing");
    complete(&running, "Running answer").await;
    let earlier = next_attempt(&requests).await;
    assert_eq!(transcript(&earlier).last(), Some(&user("Earlier")));
    complete(&earlier, "Earlier answer").await;
    wait_for(&events, |session| {
        session.pending.len() == 1
            && session
                .runs
                .iter()
                .all(|run| run.status == RunStatus::Complete)
    })
    .await;
    assert_no_attempt(&requests, "a held head starts nothing").await;

    engine
        .release_pending(session.id, held.message_id)
        .await
        .expect("cancel the edit");
    let released = next_attempt(&requests).await;
    assert_eq!(transcript(&released).last(), Some(&user("Held")));
    complete(&released, "Held answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    assert!(matches!(
        engine.hold_pending(session.id, held.message_id).await,
        Err(ChatError::AlreadySent)
    ));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn saving_a_held_edit_sends_the_new_text_in_the_same_place() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Save held".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let running = next_attempt(&requests).await;
    let edited = engine
        .submit(session.id, "Draft".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");
    engine
        .submit(session.id, "After".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");
    engine
        .hold_pending(session.id, edited.message_id)
        .await
        .expect("hold");
    complete(&running, "Running answer").await;
    wait_for(&events, |session| session.pending.len() == 2).await;
    assert_no_attempt(&requests, "the held head blocks dispatch").await;

    engine
        .edit_pending(session.id, edited.message_id, "Final".to_owned())
        .await
        .expect("save releases the hold");
    let attempt = next_attempt(&requests).await;
    assert_eq!(
        transcript(&attempt),
        vec![user("Running"), reply("Running answer"), user("Final")]
    );
    complete(&attempt, "Final answer").await;
    let last = next_attempt(&requests).await;
    assert_eq!(transcript(&last).last(), Some(&user("After")));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn steering_goes_ahead_of_queued_and_held_rows() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Steer past hold".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let _running = next_attempt(&requests).await;
    engine
        .submit(session.id, "Earlier".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");
    let held = engine
        .submit(session.id, "Held".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");
    engine
        .hold_pending(session.id, held.message_id)
        .await
        .expect("hold");

    engine
        .submit(session.id, "Steer".to_owned(), InputMode::Steer, model())
        .await
        .expect("steer");
    let steered = next_attempt(&requests).await;
    assert_eq!(
        transcript(&steered),
        vec![user("Running"), user("Steer")],
        "the steer answers with the stopped input; queued rows wait"
    );
    complete(&steered, "Combined answer").await;
    let earlier = next_attempt(&requests).await;
    assert_eq!(transcript(&earlier).last(), Some(&user("Earlier")));
    complete(&earlier, "Earlier answer").await;
    wait_for(&events, |session| session.pending.len() == 1).await;
    assert_no_attempt(&requests, "dispatch stops at the held row").await;

    engine
        .release_pending(session.id, held.message_id)
        .await
        .expect("release");
    let held_attempt = next_attempt(&requests).await;
    assert_eq!(transcript(&held_attempt).last(), Some(&user("Held")));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn messages_taken_from_the_tray_after_a_failure_read_above_their_reply() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Failure order".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "First".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let failing = next_attempt(&requests).await;
    let mut queued = Vec::new();

    for text in ["hey 1", "hey 2", "hey 3"] {
        queued.push(
            engine
                .submit(session.id, text.to_owned(), InputMode::Queue, model())
                .await
                .expect("queue"),
        );
    }
    fail(&failing).await;
    let failed = wait_for(&events, |session| session.paused).await;
    assert_eq!(shown(&failed), vec![user("First"), reply("")]);

    engine.resume(session.id).await.expect("resume");
    let retry = next_attempt(&requests).await;
    assert!(
        transcript(&retry)
            .iter()
            .all(|(_, content)| !content.starts_with("hey")),
        "Resume retries only the failed batch"
    );
    complete(&retry, "Answer first").await;

    let dispatched = next_attempt(&requests).await;
    let state = engine.session(session.id).await.expect("load");
    assert_eq!(
        shown(&state),
        vec![
            user("First"),
            reply(""),
            reply("Answer first"),
            user("hey 1"),
            reply(""),
        ]
    );
    fail(&dispatched).await;
    wait_for(&events, |session| session.paused).await;

    engine
        .steer_now(session.id, queued[2].message_id)
        .await
        .expect("steer from the tray");
    let steered = next_attempt(&requests).await;
    let state = engine.session(session.id).await.expect("load");
    assert_eq!(
        &shown(&state)[3..],
        &[user("hey 1"), reply(""), user("hey 3"), reply("")]
    );
    complete(&steered, "Batch answer").await;

    let second = next_attempt(&requests).await;
    assert_eq!(transcript(&second).last(), Some(&user("hey 2")));
    complete(&second, "Second answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn steering_past_three_queued_messages_keeps_them_queued_in_order() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Steer past queue".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Running".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let _running = next_attempt(&requests).await;

    for text in ["q1", "q2", "q3"] {
        engine
            .submit(session.id, text.to_owned(), InputMode::Queue, model())
            .await
            .expect("queue");
    }
    engine
        .submit(session.id, "Steer".to_owned(), InputMode::Steer, model())
        .await
        .expect("steer");

    let steered = next_attempt(&requests).await;
    assert_eq!(transcript(&steered), vec![user("Running"), user("Steer")]);
    let state = engine.session(session.id).await.expect("load");
    assert_eq!(state.pending.len(), 5, "the queue stays behind the steer");
    complete(&steered, "Steered answer").await;

    for text in ["q1", "q2", "q3"] {
        let attempt = next_attempt(&requests).await;
        assert_eq!(transcript(&attempt).last(), Some(&user(text)));
        complete(&attempt, "Answer").await;
    }
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    let users = finished
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        users,
        ["Running", "Steer", "q1", "q2", "q3"],
        "the transcript reads in the order the turns ran"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn steering_while_paused_goes_ahead_of_the_tray() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Paused steer".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "First".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let failing = next_attempt(&requests).await;
    engine
        .submit(session.id, "Queued".to_owned(), InputMode::Queue, model())
        .await
        .expect("queue");
    fail(&failing).await;
    wait_for(&events, |session| session.paused).await;

    engine
        .submit(session.id, "Steer".to_owned(), InputMode::Steer, model())
        .await
        .expect("steer while paused");
    let steered = next_attempt(&requests).await;
    assert_eq!(transcript(&steered), vec![user("First"), user("Steer")]);
    let state = engine.session(session.id).await.expect("load");
    assert!(!state.paused);
    assert_eq!(
        shown(&state),
        vec![user("First"), reply(""), user("Steer"), reply("")],
        "the tray message waits, out of the transcript"
    );
    complete(&steered, "Steered answer").await;
    let queued = next_attempt(&requests).await;
    assert_eq!(transcript(&queued).last(), Some(&user("Queued")));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn instructions_and_chat_context_lead_every_reply_and_chat_context_is_saved() {
    let database = TestDb::new();
    let (first_backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, first_backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Postgres migration".to_owned())
        .await
        .expect("create");
    let too_long = "x".repeat(MAX_INSTRUCTIONS_BYTES + 1);

    engine
        .configure(EngineSettings {
            instructions: "Never use em dashes.".to_owned(),
            ..EngineSettings::default()
        })
        .await
        .expect("instructions");
    let updated = engine
        .set_chat_context(session.id, Some("  Postgres 17 migration \n".to_owned()))
        .await
        .expect("chat context");

    assert_eq!(
        updated.chat_context.as_deref(),
        Some("Postgres 17 migration")
    );
    assert!(matches!(
        engine
            .configure(EngineSettings {
                instructions: too_long.clone(),
                ..EngineSettings::default()
            })
            .await,
        Err(ChatError::InstructionsTooLong { .. })
    ));
    assert!(matches!(
        engine.set_chat_context(session.id, Some(too_long)).await,
        Err(ChatError::InstructionsTooLong { .. })
    ));

    engine
        .submit(
            session.id,
            "Ask me about channels".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit");
    let attempt = next_attempt(&requests).await;
    let messages = &attempt.request.messages;

    assert_eq!(messages[0].role, Role::System);
    assert!(messages[0].content.ends_with("Never use em dashes."));
    assert_eq!(messages[1].role, Role::System);
    assert!(messages[1].content.ends_with("Postgres 17 migration"));
    assert_eq!(messages[2].content, "Ask me about channels");

    complete(&attempt, "What does a nil channel do?").await;
    let finished = wait_for(&events, |session| session.pending.is_empty()).await;
    let manifest = &finished.runs[0].context;

    assert_eq!(manifest.instructions_bytes, "Never use em dashes.".len());
    assert_eq!(manifest.chat_context_bytes, "Postgres 17 migration".len());

    let exported: serde_json::Value =
        serde_json::from_str(&engine.export_session(session.id).await.expect("export"))
            .expect("valid JSON");
    assert_eq!(exported["session"]["chat_context"], "Postgres 17 migration");
    engine.shutdown().await.expect("shutdown");

    // Instructions belong to the app's settings, so a reopened engine has none until set.
    let (reopened_backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, reopened_backend, &Handle::current())
        .await
        .expect("reopen");
    let reopened = engine.session(session.id).await.expect("load");

    assert_eq!(
        reopened.chat_context.as_deref(),
        Some("Postgres 17 migration")
    );

    engine
        .submit(
            session.id,
            "Next question".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("submit after reopen");
    let attempt = next_attempt(&requests).await;

    assert!(
        attempt.request.messages[0]
            .content
            .ends_with("Postgres 17 migration")
    );
    assert!(
        !attempt
            .request
            .messages
            .iter()
            .any(|message| message.content.contains("em dashes"))
    );

    let cleared = engine
        .set_chat_context(session.id, Some("   ".to_owned()))
        .await
        .expect("clear");

    assert_eq!(cleared.chat_context, None);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_whitespace_only_partial_is_retried_rather_than_continued() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Blank partial".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Question".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let first = next_attempt(&requests).await;
    first
        .output
        .send(Ok(StreamEvent::TextDelta(" \n\n ".to_owned())))
        .await
        .expect("blank partial");
    wait_for(&events, |session| {
        session
            .messages
            .iter()
            .any(|message| message.content == " \n\n ")
    })
    .await;
    engine.stop(session.id).await.expect("stop");

    engine.resume(session.id).await.expect("resume");

    let retry = next_attempt(&requests).await;
    assert_eq!(transcript(&retry), vec![user("Question")]);
    assert!(
        retry
            .request
            .messages
            .iter()
            .all(|message| !message.content.contains("prior attempt")),
        "nothing was written, so there is nothing to continue"
    );
    complete(&retry, "Answer").await;
    wait_for(&events, |session| session.pending.is_empty()).await;
    engine
        .submit(session.id, "Next".to_owned(), InputMode::Queue, model())
        .await
        .expect("send next");
    let next = next_attempt(&requests).await;
    assert_eq!(
        transcript(&next),
        vec![user("Question"), reply("Answer"), user("Next")],
        "the blank stopped reply is not replayed"
    );
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_partial_continued_after_an_empty_retry_gets_only_the_continuation_note() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Two retries".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Question".to_owned(), InputMode::Queue, model())
        .await
        .expect("send");
    let first = next_attempt(&requests).await;
    first
        .output
        .send(Ok(StreamEvent::TextDelta("Useful partial".to_owned())))
        .await
        .expect("partial");
    fail(&first).await;
    wait_for(&events, |session| session.last_error.is_some()).await;
    engine.resume(session.id).await.expect("first retry");
    let empty = next_attempt(&requests).await;
    fail(&empty).await;
    wait_for(&events, |session| {
        session.runs.len() == 2 && session.last_error.is_some()
    })
    .await;

    engine.resume(session.id).await.expect("second retry");

    let third = next_attempt(&requests).await;
    let transcript = transcript(&third);
    assert_eq!(transcript[..2], [user("Question"), reply("Useful partial")]);
    assert_eq!(transcript.len(), 3);
    assert_eq!(transcript[2].0, Role::System);
    assert!(transcript[2].1.contains("prior attempt"));
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn editing_the_first_queued_input_retitles_from_the_new_text() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open_with_config(
        &database.0,
        backend,
        &Handle::current(),
        EngineConfig {
            context_budget_bytes: Some(256),
            ..EngineConfig::default()
        },
    )
    .await
    .expect("open");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session(halfstep_core::DEFAULT_TITLE.to_owned())
        .await
        .expect("create");
    let first = engine
        .submit(
            session.id,
            format!("Original headline\n{}", "x".repeat(300)),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("accept an input too long to start");
    wait_for(&events, |session| session.paused).await;

    let edited = engine
        .edit_pending(
            session.id,
            first.message_id,
            format!("Edited headline\n{}", "y".repeat(300)),
        )
        .await
        .expect("edit the queued input");
    let after_edit = engine.export_session(session.id).await.expect("export");
    assert!(!after_edit.contains("Original"), "{after_edit}");
    assert!(after_edit.contains("Edited headline"));
    let withdrawn = engine
        .remove_queued(session.id, first.message_id)
        .await
        .expect("withdraw it");

    assert_eq!(edited.title, "Edited headline");
    assert_eq!(withdrawn.title, halfstep_core::DEFAULT_TITLE);
    let exported = engine.export_session(session.id).await.expect("export");
    assert!(!exported.contains("headline"), "{exported}");
    assert!(requests.try_recv().is_err(), "nothing was sent");
    engine.shutdown().await.expect("shutdown");
}
