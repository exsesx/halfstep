//! Pausing, stopping, holding, and starting the queue across conversations.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatError, ChatRequest, ChatStream,
    EngineConfig, EngineEvent, FailureKind, ImageInput, InputMode, MessageId, ModelSelection,
    Provider, Role, RunStatus, SessionId, SessionSnapshot, StreamEvent,
};
use rusqlite::Connection;
use tokio::runtime::Handle;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("halfstep-queue-{}.sqlite", uuid::Uuid::new_v4())))
    }

    fn connect(&self) -> Connection {
        Connection::open(&self.0).expect("open fixture database directly")
    }

    fn journal_kinds(&self, id: SessionId) -> Vec<String> {
        let connection = self.connect();
        let mut statement = connection
            .prepare("SELECT payload FROM events WHERE session_id = ?1 ORDER BY sequence")
            .expect("prepare journal query");

        statement
            .query_map([id.to_string()], |row| row.get::<_, String>(0))
            .expect("query journal")
            .map(|payload| {
                let payload: serde_json::Value =
                    serde_json::from_str(&payload.expect("read payload")).expect("JSON");

                payload["kind"].as_str().expect("event kind").to_owned()
            })
            .collect()
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
    }
}

struct Attempt {
    request: ChatRequest,
    output: Sender<Result<StreamEvent, BackendError>>,
}

impl Attempt {
    fn users(&self) -> Vec<&str> {
        self.request
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.content.as_str())
            .collect()
    }

    fn last_user(&self) -> &str {
        self.request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map_or("", |message| message.content.as_str())
    }

    async fn delta(&self, text: &str) {
        let _ = self
            .output
            .send(Ok(StreamEvent::TextDelta(text.to_owned())))
            .await;
    }

    async fn complete(&self, text: &str) {
        self.delta(text).await;
        let _ = self
            .output
            .send(Ok(StreamEvent::Completed {
                finish_reason: Some("stop".to_owned()),
            }))
            .await;
    }

    async fn fail(&self) {
        let _ = self
            .output
            .send(Err(BackendError::new(
                FailureKind::ModelUnavailable,
                "model is unavailable",
            )))
            .await;
    }
}

struct TestBackend {
    requests: Sender<Attempt>,
}

impl Backend for TestBackend {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        Box::pin(async move {
            let (output, receiver) = async_channel::bounded(8);
            self.requests
                .send(Attempt { request, output })
                .await
                .map_err(|_| BackendError::new(FailureKind::Interrupted, "test closed"))?;
            let stream = futures_util::stream::unfold(receiver, |receiver| async move {
                receiver.recv().await.ok().map(|event| (event, receiver))
            });

            Ok(Box::pin(stream) as ChatStream)
        })
    }
}

struct Fixture {
    engine: ChatEngine,
    requests: Receiver<Attempt>,
    events: Receiver<EngineEvent>,
}

impl Fixture {
    async fn open(database: &TestDb) -> Self {
        Self::open_with(database, EngineConfig::default()).await
    }

    async fn open_with(database: &TestDb, config: EngineConfig) -> Self {
        let (requests, receiver) = async_channel::bounded(8);
        let engine = ChatEngine::open_with_config(
            &database.0,
            Arc::new(TestBackend { requests }),
            &Handle::current(),
            config,
        )
        .await
        .expect("open fixture storage");
        let events = engine.subscribe().await.expect("subscribe");

        Self {
            engine,
            requests: receiver,
            events,
        }
    }

    async fn create(&self) -> SessionId {
        self.engine
            .create_session("Queue".to_owned())
            .await
            .expect("create session")
            .id
    }

    async fn send(&self, session: SessionId, text: &str, mode: InputMode) -> MessageId {
        self.engine
            .submit(session, text.to_owned(), mode, model())
            .await
            .expect("accept input")
            .message_id
    }

    async fn load(&self, session: SessionId) -> SessionSnapshot {
        self.engine.session(session).await.expect("load session")
    }

    async fn attempt(&self) -> Attempt {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .expect("provider attempt is scheduled")
            .expect("test backend stays open")
    }

    async fn assert_no_attempt(&self, why: &str) {
        let attempt = tokio::time::timeout(Duration::from_millis(200), self.requests.recv()).await;

        assert!(attempt.is_err(), "{why}");
    }

    /// Every storage failure reported so far, reading all unread events.
    async fn storage_failures(&self) -> usize {
        let mut failures = 0;

        while let Ok(Ok(event)) =
            tokio::time::timeout(Duration::from_millis(200), self.events.recv()).await
        {
            failures += usize::from(matches!(event, EngineEvent::StorageFailed(_)));
        }

        failures
    }

    async fn wait_for(
        &self,
        session: SessionId,
        condition: impl Fn(&SessionSnapshot) -> bool,
    ) -> SessionSnapshot {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(changed) =
                    support::follow(self.events.recv().await.expect("worker stays open"))
                    && changed.id == session
                    && condition(&changed)
                {
                    return changed;
                }
            }
        })
        .await
        .expect("expected transition occurs")
    }

    /// Sends `text` and lets its reply finish.
    async fn exchange(&self, session: SessionId, text: &str) {
        self.send(session, text, InputMode::Queue).await;
        self.attempt().await.complete("Answer").await;
        self.wait_for(session, |state| state.pending.is_empty())
            .await;
    }
}

fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::OpenAi,
        model: "fixture-model".to_owned(),
        account_id: None,
        display_name: None,
    }
}

/// An identity no conversation or message has.
fn unknown<T: serde::de::DeserializeOwned>() -> T {
    serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).expect("decode identity")
}

fn running(session: &SessionSnapshot) -> bool {
    session
        .runs
        .last()
        .is_some_and(|run| run.status == RunStatus::Running)
}

#[tokio::test]
async fn a_queued_send_on_a_stopped_conversation_joins_the_stopped_turn() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    fixture.send(session, "Stopped", InputMode::Queue).await;
    fixture.attempt().await;
    let stopped = fixture.engine.stop(session).await.expect("stop");
    assert!(stopped.paused);

    fixture.send(session, "Later", InputMode::Queue).await;

    assert!(!fixture.load(session).await.paused);
    let joined = fixture.attempt().await;
    assert_eq!(
        joined.users(),
        ["Stopped", "Later"],
        "one reply answers the stopped input and the new one"
    );
    joined.complete("Joined answer").await;
    let finished = fixture
        .wait_for(session, |state| state.pending.is_empty())
        .await;
    assert!(!finished.paused);
    fixture
        .assert_no_attempt("nothing stopped runs again on its own")
        .await;
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_queued_send_after_a_failure_starts_and_clears_the_error() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    fixture.send(session, "Failed", InputMode::Queue).await;
    fixture.attempt().await.fail().await;
    let failed = fixture
        .wait_for(session, |state| state.last_error.is_some())
        .await;
    assert!(failed.paused);

    fixture
        .send(session, "Ask about screen", InputMode::Queue)
        .await;

    let accepted = fixture.load(session).await;
    assert!(!accepted.paused);
    assert_eq!(accepted.last_error, None);
    assert_eq!(accepted.last_failure, None);
    assert_eq!(
        fixture.attempt().await.users(),
        ["Failed", "Ask about screen"],
        "the screen question is answered together with the failed turn"
    );
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn withdrawing_a_blocked_input_leaves_an_idle_unpaused_conversation() {
    let database = TestDb::new();
    let fixture = Fixture::open_with(
        &database,
        EngineConfig {
            context_budget_bytes: Some(1024),
            ..EngineConfig::default()
        },
    )
    .await;
    let session = fixture.create().await;
    let blocked = fixture
        .send(session, &"x".repeat(4 * 1024), InputMode::Queue)
        .await;
    let paused = fixture
        .wait_for(session, |state| state.last_error.is_some())
        .await;
    assert!(paused.paused);

    let withdrawn = fixture
        .engine
        .remove_queued(session, blocked)
        .await
        .expect("withdraw");

    assert!(withdrawn.pending.is_empty());
    assert!(!withdrawn.paused);
    assert_eq!(withdrawn.last_error, None);
    assert_eq!(withdrawn.last_failure, None);
    fixture.send(session, "Short", InputMode::Queue).await;
    assert_eq!(fixture.attempt().await.last_user(), "Short");
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stop_after_the_reply_finished_changes_nothing() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    fixture.exchange(session, "Question").await;
    let journal = database.journal_kinds(session);

    let stopped = fixture.engine.stop(session).await.expect("stop");

    assert!(!stopped.paused);
    assert_eq!(stopped.runs[0].status, RunStatus::Complete);
    assert_eq!(
        database.journal_kinds(session),
        journal,
        "nothing journaled"
    );
    fixture.send(session, "Next", InputMode::Queue).await;
    assert_eq!(fixture.attempt().await.last_user(), "Next");
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stop_racing_a_completion_leaves_the_finished_reply_alone() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    fixture.send(session, "Question", InputMode::Queue).await;
    let attempt = fixture.attempt().await;

    attempt.complete("Answer").await;
    let stopped = fixture.engine.stop(session).await.expect("stop");

    let settled = fixture.load(session).await;
    assert_eq!(settled, stopped);
    match settled.runs[0].status {
        RunStatus::Complete => {
            assert!(!settled.paused, "a finished reply leaves nothing to pause");
            assert!(settled.pending.is_empty());
        }
        RunStatus::Stopped => {
            assert!(settled.paused, "stopped before the completion arrived");
            assert_eq!(settled.pending.len(), 1);
        }
        status => panic!("unexpected run status {status:?}"),
    }
    assert_eq!(
        database
            .journal_kinds(session)
            .iter()
            .filter(|kind| *kind == "paused")
            .count(),
        0
    );
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn creating_a_conversation_keeps_a_running_reply() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let first = fixture.create().await;
    fixture.send(first, "Question", InputMode::Queue).await;
    let attempt = fixture.attempt().await;

    let second = fixture.create().await;
    fixture.load(second).await;

    let still = fixture.load(first).await;
    assert!(running(&still) && !still.paused);
    attempt.complete("Answer").await;
    let finished = fixture
        .wait_for(first, |state| state.pending.is_empty())
        .await;
    assert_eq!(finished.runs[0].status, RunStatus::Complete);
    assert_eq!(finished.messages[1].content, "Answer");
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn rejected_commands_elsewhere_keep_a_running_reply() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let first = fixture.create().await;
    let other = fixture.create().await;
    fixture.send(first, "Question", InputMode::Queue).await;
    let _attempt = fixture.attempt().await;
    let missing: SessionId = unknown();

    let submitted = fixture
        .engine
        .submit(missing, "Lost".to_owned(), InputMode::Queue, model())
        .await;
    let resumed = fixture.engine.resume(missing).await;
    let rebound = fixture.engine.resume_with_selection(missing, model()).await;
    let steered = fixture.engine.steer_now(other, unknown()).await;

    assert!(matches!(submitted, Err(ChatError::NotFound(_))));
    assert!(matches!(resumed, Err(ChatError::NotFound(_))));
    assert!(matches!(rebound, Err(ChatError::NotFound(_))));
    assert!(matches!(steered, Err(ChatError::NotQueued)));
    let still = fixture.load(first).await;
    assert!(running(&still) && !still.paused);
    fixture.assert_no_attempt("nothing new started").await;
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn moving_a_hold_frees_the_earlier_row_and_a_stale_release_keeps_the_new_one() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    fixture.send(session, "Running", InputMode::Queue).await;
    let running_attempt = fixture.attempt().await;
    let first = fixture.send(session, "First", InputMode::Queue).await;
    let second = fixture.send(session, "Second", InputMode::Queue).await;
    fixture
        .engine
        .hold_pending(session, first)
        .await
        .expect("hold first");
    running_attempt.complete("Running answer").await;
    fixture
        .wait_for(session, |state| state.pending.len() == 2)
        .await;
    fixture
        .assert_no_attempt("the held row blocks dispatch")
        .await;

    fixture
        .engine
        .hold_pending(session, second)
        .await
        .expect("move the hold");

    let freed = fixture.attempt().await;
    assert_eq!(freed.last_user(), "First");
    fixture
        .engine
        .release_pending(session, first)
        .await
        .expect("a late release of the old row");
    freed.complete("First answer").await;
    fixture
        .wait_for(session, |state| state.pending.len() == 1)
        .await;
    fixture
        .assert_no_attempt("the row being edited stays held")
        .await;
    fixture
        .engine
        .release_pending(session, second)
        .await
        .expect("release the edited row");
    assert_eq!(fixture.attempt().await.last_user(), "Second");
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_queued_input_whose_file_is_missing_pauses_without_a_storage_failure() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    fixture.send(session, "Running", InputMode::Queue).await;
    let running_attempt = fixture.attempt().await;
    fixture
        .engine
        .submit_with_images(
            session,
            "With a file".to_owned(),
            InputMode::Queue,
            model(),
            vec![ImageInput {
                mime_type: halfstep_core::PDF_MIME_TYPE.to_owned(),
                data: b"%PDF-1.7 fixture".to_vec(),
                name: None,
                pages: Some(1),
            }],
        )
        .await
        .expect("queue a file");
    database
        .connect()
        .execute("DELETE FROM images", [])
        .expect("lose the file");

    running_attempt.complete("Answer").await;

    let paused = fixture
        .wait_for(session, |state| state.last_error.is_some())
        .await;
    assert!(paused.paused);
    assert_eq!(paused.pending.len(), 1, "the input stays queued for Resume");
    assert!(
        paused
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("could not start"))
    );
    assert_eq!(fixture.storage_failures().await, 0);
    fixture.assert_no_attempt("nothing started").await;
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_run_that_cannot_be_recorded_pauses_and_resumes_once_storage_returns() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let session = fixture.create().await;
    database
        .connect()
        .execute_batch(
            "CREATE TRIGGER refuse_runs BEFORE INSERT ON events
             WHEN json_extract(NEW.payload, '$.kind') = 'run_started'
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
        )
        .expect("refuse run records");

    fixture.send(session, "Question", InputMode::Queue).await;

    let paused = fixture
        .wait_for(session, |state| state.last_error.is_some())
        .await;
    assert!(paused.paused && paused.runs.is_empty());
    assert_eq!(fixture.storage_failures().await, 1);
    fixture.assert_no_attempt("no run was recorded").await;
    database
        .connect()
        .execute_batch("DROP TRIGGER refuse_runs;")
        .expect("storage returns");
    fixture.engine.resume(session).await.expect("resume");
    assert_eq!(fixture.attempt().await.last_user(), "Question");
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resuming_a_conversation_with_nothing_waiting_keeps_another_reply_running() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let idle = fixture.create().await;
    let busy = fixture.create().await;
    fixture.send(busy, "Question", InputMode::Queue).await;
    let attempt = fixture.attempt().await;
    let journal = database.journal_kinds(idle);

    fixture.engine.resume(idle).await.expect("resume");

    let still = fixture.load(busy).await;
    assert!(running(&still) && !still.paused);
    assert_eq!(database.journal_kinds(idle), journal, "nothing journaled");
    attempt.complete("Answer").await;
    fixture
        .wait_for(busy, |state| state.pending.is_empty())
        .await;
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn releasing_a_hold_while_another_conversation_replies_pauses_for_resume() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let held = fixture.create().await;
    let busy = fixture.create().await;
    fixture.send(held, "Running", InputMode::Queue).await;
    let running_attempt = fixture.attempt().await;
    let waiting = fixture.send(held, "Waiting", InputMode::Queue).await;
    fixture
        .engine
        .hold_pending(held, waiting)
        .await
        .expect("hold");
    running_attempt.complete("Running answer").await;
    fixture
        .wait_for(held, |state| state.pending.len() == 1)
        .await;
    fixture.send(busy, "Question", InputMode::Queue).await;
    let busy_attempt = fixture.attempt().await;

    fixture
        .engine
        .release_pending(held, waiting)
        .await
        .expect("release");

    assert!(fixture.load(held).await.paused, "Resume starts it");
    assert!(running(&fixture.load(busy).await));
    busy_attempt.complete("Answer").await;
    fixture
        .wait_for(busy, |state| state.pending.is_empty())
        .await;
    fixture
        .assert_no_attempt("the other conversation waits for Resume")
        .await;
    fixture.engine.resume(held).await.expect("resume");
    assert_eq!(fixture.attempt().await.last_user(), "Waiting");
    fixture.engine.shutdown().await.expect("shutdown");
}
