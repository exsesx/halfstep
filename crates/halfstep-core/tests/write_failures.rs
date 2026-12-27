//! Failed writes while a reply streams, injected with a trigger that refuses journal rows.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatError, ChatRequest, ChatStream,
    EngineEvent, FailureKind, InputMode, MessageStatus, ModelSelection, Provider, Role, RunStatus,
    SessionId, SessionSnapshot, StreamEvent,
};
use rusqlite::Connection;
use tokio::runtime::Handle;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "halfstep-write-failures-{}.sqlite",
            uuid::Uuid::new_v4()
        )))
    }

    fn connect(&self) -> Connection {
        Connection::open(&self.0).expect("open fixture database directly")
    }

    /// Fails every journal insert, and so every checkpoint and commit, as a full disk would.
    fn refuse_writes(&self) {
        self.connect()
            .execute_batch(
                "CREATE TRIGGER refuse_writes BEFORE INSERT ON events
                 BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
            )
            .expect("install failing trigger");
    }

    fn allow_writes(&self) {
        self.connect()
            .execute_batch("DROP TRIGGER refuse_writes;")
            .expect("remove failing trigger");
    }

    /// The snapshot as stored, without the worker's memory or journal replay.
    fn stored(&self, id: SessionId) -> SessionSnapshot {
        let snapshot: String = self
            .connect()
            .query_row(
                "SELECT snapshot FROM snapshots WHERE session_id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .expect("read stored snapshot");

        serde_json::from_str(&snapshot).expect("decode stored snapshot")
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

struct TestBackend(Sender<Attempt>);

struct Attempt {
    output: Sender<Result<StreamEvent, BackendError>>,
}

impl Backend for TestBackend {
    fn stream(&self, _request: ChatRequest) -> BackendFuture<'_> {
        Box::pin(async move {
            let (output, receiver) = async_channel::bounded(8);
            self.0.send(Attempt { output }).await.map_err(|_| {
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
    let (sender, receiver) = async_channel::bounded(8);

    (Arc::new(TestBackend(sender)), receiver)
}

fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::OpenAi,
        model: "fixture-model".to_owned(),
        account_id: None,
        display_name: None,
    }
}

async fn open(database: &TestDb, backend: &Arc<dyn Backend>) -> ChatEngine {
    ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open test storage")
}

async fn next_attempt(requests: &Receiver<Attempt>) -> Attempt {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("provider attempt should be scheduled")
        .expect("test backend remains open")
}

async fn assert_no_attempt(requests: &Receiver<Attempt>, why: &str) {
    let attempt = tokio::time::timeout(Duration::from_millis(200), requests.recv()).await;

    assert!(attempt.is_err(), "{why}");
}

async fn stream_text(attempt: &Attempt, events: &Receiver<EngineEvent>, text: &str, whole: &str) {
    attempt
        .output
        .send(Ok(StreamEvent::TextDelta(text.to_owned())))
        .await
        .expect("stream accepts text");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(session) = support::follow(events.recv().await.expect("worker open"))
                && session
                    .messages
                    .iter()
                    .any(|message| message.content == whole)
            {
                return;
            }
        }
    })
    .await
    .expect("streamed text arrives");
}

/// Waits for the worker to report a refused write; the periodic checkpoint finds it.
async fn storage_failed(events: &Receiver<EngineEvent>) -> ChatError {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineEvent::StorageFailed(error) = events.recv().await.expect("worker open") {
                return error;
            }
        }
    })
    .await
    .expect("the refused write is reported")
}

/// A conversation answering "Question" with "Saved" checkpointed to the journal.
async fn streaming(
    engine: &ChatEngine,
    events: &Receiver<EngineEvent>,
    requests: &Receiver<Attempt>,
) -> (SessionId, Attempt) {
    let session = engine
        .create_session("Write failure".to_owned())
        .await
        .expect("create");
    engine
        .submit(session.id, "Question".to_owned(), InputMode::Queue, model())
        .await
        .expect("submit");
    let attempt = next_attempt(requests).await;

    stream_text(&attempt, events, "Saved", "Saved").await;
    // Export checkpoints the active run first.
    engine.export_session(session.id).await.expect("checkpoint");

    (session.id, attempt)
}

fn reply(session: &SessionSnapshot) -> (&str, MessageStatus) {
    let message = session
        .messages
        .iter()
        .rfind(|message| message.role == Role::Assistant)
        .expect("an assistant reply");

    (&message.content, message.status)
}

#[tokio::test]
async fn a_refused_checkpoint_stops_the_run_and_keeps_its_text_until_storage_returns() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = open(&database, &backend).await;
    let events = engine.subscribe().await.expect("subscribe");
    let (id, attempt) = streaming(&engine, &events, &requests).await;

    database.refuse_writes();
    stream_text(&attempt, &events, " and unsaved", "Saved and unsaved").await;
    storage_failed(&events).await;

    let kept = engine.session(id).await.expect("load kept state");
    assert_eq!(
        reply(&kept),
        ("Saved and unsaved", MessageStatus::Interrupted)
    );
    assert_eq!(kept.runs.len(), 1);
    assert_eq!(kept.runs[0].status, RunStatus::Interrupted);
    assert!(kept.paused, "nothing continues without an explicit Resume");
    assert_eq!(
        database.stored(id).runs[0].status,
        RunStatus::Running,
        "the interruption is not durable yet"
    );

    assert!(matches!(
        engine.resume(id).await,
        Err(ChatError::Storage(_))
    ));
    assert_no_attempt(&requests, "no second run starts beside an unsaved one").await;

    database.allow_writes();
    engine
        .shutdown()
        .await
        .expect("shutdown writes the kept state");

    let reopened = open(&database, &backend).await;
    let recovered = reopened.session(id).await.expect("load after restart");
    reopened.shutdown().await.expect("shutdown reopened");

    assert_eq!(
        reply(&recovered),
        ("Saved and unsaved", MessageStatus::Interrupted)
    );
    assert_eq!(recovered.runs.len(), 1);
    assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
    assert!(recovered.paused);
    assert_no_attempt(&requests, "recovery starts no provider work").await;
}

#[tokio::test]
async fn a_refused_final_write_is_saved_before_the_next_change_to_its_conversation() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = open(&database, &backend).await;
    let events = engine.subscribe().await.expect("subscribe");
    let (id, attempt) = streaming(&engine, &events, &requests).await;

    stream_text(&attempt, &events, ", whole reply", "Saved, whole reply").await;
    database.refuse_writes();
    attempt
        .output
        .send(Ok(StreamEvent::Completed {
            finish_reason: Some("stop".to_owned()),
        }))
        .await
        .expect("complete");
    storage_failed(&events).await;

    let kept = engine.session(id).await.expect("load kept state");
    assert_eq!(
        reply(&kept),
        ("Saved, whole reply", MessageStatus::Complete)
    );
    assert_eq!(kept.runs[0].status, RunStatus::Complete);
    assert!(kept.pending.is_empty());

    database.allow_writes();
    engine
        .submit(id, "Next".to_owned(), InputMode::Queue, model())
        .await
        .expect("submit after storage returns");
    let next = next_attempt(&requests).await;

    let stored = database.stored(id);
    assert_eq!(stored.runs[0].status, RunStatus::Complete);
    assert_eq!(stored.messages[1].content, "Saved, whole reply");
    assert_eq!(stored.messages[1].status, MessageStatus::Complete);
    let kinds = database.journal_kinds(id);
    let finished = kinds.iter().position(|kind| kind == "run_finished");
    let accepted = kinds.iter().rposition(|kind| kind == "accepted");
    assert!(
        finished.is_some() && finished < accepted,
        "the kept state is journaled before the change built on it: {kinds:?}"
    );

    next.output
        .send(Ok(StreamEvent::Completed {
            finish_reason: Some("stop".to_owned()),
        }))
        .await
        .expect("complete next");
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_refused_shutdown_keeps_the_engine_and_its_unsaved_reply() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = open(&database, &backend).await;
    let events = engine.subscribe().await.expect("subscribe");
    let (id, attempt) = streaming(&engine, &events, &requests).await;

    database.refuse_writes();
    stream_text(&attempt, &events, " and kept", "Saved and kept").await;
    storage_failed(&events).await;

    assert!(
        matches!(engine.shutdown().await, Err(ChatError::Storage(_))),
        "shutdown reports the state it could not save"
    );
    let kept = engine
        .session(id)
        .await
        .expect("engine still serves commands");
    assert_eq!(reply(&kept), ("Saved and kept", MessageStatus::Interrupted));

    database.allow_writes();
    engine
        .shutdown()
        .await
        .expect("shutdown once storage returns");

    let reopened = open(&database, &backend).await;
    let recovered = reopened.session(id).await.expect("load after restart");
    reopened.shutdown().await.expect("shutdown reopened");

    assert_eq!(
        reply(&recovered),
        ("Saved and kept", MessageStatus::Interrupted)
    );
    assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
    assert!(recovered.paused);
    assert_no_attempt(&requests, "recovery starts no provider work").await;
}

#[tokio::test]
async fn a_reply_that_still_cannot_be_saved_recovers_from_its_last_checkpoint() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = open(&database, &backend).await;
    let events = engine.subscribe().await.expect("subscribe");
    let (id, attempt) = streaming(&engine, &events, &requests).await;

    database.refuse_writes();
    stream_text(&attempt, &events, " and lost", "Saved and lost").await;
    let reported = storage_failed(&events).await;
    let refused = engine
        .close()
        .await
        .expect_err("close reports the failed write");

    assert!(matches!(refused, ChatError::Storage(failure) if !failure.is_full()));
    assert_eq!(reported, refused, "the event preserves the SQLite error");
    assert!(
        matches!(engine.session(id).await, Err(ChatError::Closed)),
        "close stops the worker even when saving fails"
    );

    database.allow_writes();
    let reopened = open(&database, &backend).await;
    let recovered = reopened.session(id).await.expect("load after restart");
    reopened.shutdown().await.expect("shutdown reopened");

    assert_eq!(reply(&recovered), ("Saved", MessageStatus::Interrupted));
    assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
    assert!(recovered.paused);
    assert_no_attempt(&requests, "recovery starts no provider work").await;
}
