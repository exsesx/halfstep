//! Helpers shared by the integration tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatRequest, ChatStream, EngineEvent,
    FailureKind, MessageId, ModelSelection, Provider, SessionId, SessionSnapshot, StreamEvent,
    WorkingState, WorkingStateKind,
};
use rusqlite::Connection;

pub fn legacy_pin(source_message_id: MessageId, content: &str) -> WorkingState {
    WorkingState {
        kind: WorkingStateKind::Pin,
        source_message_id,
        content: content.to_owned(),
    }
}

/// Adds records as an older build would have stored them, with the engine closed.
pub async fn seed_legacy_state(
    database: &TestDb,
    engine: ChatEngine,
    id: SessionId,
    records: Vec<WorkingState>,
) {
    let mut session = engine.session(id).await.expect("load fixture");
    assert!(!session.is_running());
    engine
        .shutdown()
        .await
        .expect("close before editing fixture");

    let mut connection = database.connect();
    let transaction = connection.transaction().unwrap();
    let id = id.to_string();

    for record in records
        .iter()
        .filter(|record| record.kind == WorkingStateKind::Pin)
    {
        let event = serde_json::json!({"kind": "pinned", "record": record});
        transaction
            .execute(
                "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
                rusqlite::params![id, event.to_string()],
            )
            .unwrap();
    }

    session.working_state.extend(records);
    transaction
        .execute(
            "UPDATE sessions SET projected_sequence =
             (SELECT COALESCE(MAX(sequence), 0) FROM events WHERE session_id = ?1) WHERE id = ?1",
            [&id],
        )
        .unwrap();
    transaction
        .execute(
            "UPDATE snapshots SET snapshot = ?2 WHERE session_id = ?1",
            rusqlite::params![id, serde_json::to_string(&session).unwrap()],
        )
        .unwrap();
    transaction.commit().unwrap();
}

/// The directory owns the database and any SQLite sidecars left after a test.
pub struct TestDb(pub PathBuf, tempfile::TempDir);

impl TestDb {
    pub(crate) fn new() -> Self {
        let root = tempfile::tempdir().expect("database directory");

        Self(root.path().join("chat.sqlite"), root)
    }

    pub fn directory(&self) -> &Path {
        self.1.path()
    }

    pub fn connect(&self) -> Connection {
        Connection::open(&self.0).expect("open fixture database directly")
    }

    pub fn journal_kinds(&self, id: SessionId) -> Vec<String> {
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

pub struct Attempt {
    pub request: ChatRequest,
    pub output: Sender<Result<StreamEvent, BackendError>>,
}

struct TestBackend {
    requests: Sender<Attempt>,
}

impl Backend for TestBackend {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        stream(&self.requests, request)
    }
}

pub fn stream(requests: &Sender<Attempt>, request: ChatRequest) -> BackendFuture<'_> {
    Box::pin(async move {
        let (output, receiver) = async_channel::bounded(8);
        requests
            .send(Attempt { request, output })
            .await
            .map_err(|_| BackendError::new(FailureKind::Interrupted, "test controller closed"))?;
        let stream = futures_util::stream::unfold(receiver, |receiver| async move {
            receiver.recv().await.ok().map(|event| (event, receiver))
        });

        Ok(Box::pin(stream) as ChatStream)
    })
}

pub fn backend() -> (Arc<dyn Backend>, Receiver<Attempt>) {
    let (requests, receiver) = async_channel::bounded(8);

    (Arc::new(TestBackend { requests }), receiver)
}

pub fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::OpenAi,
        model: "fixture-model".to_owned(),
        account_id: None,
        display_name: None,
    }
}

pub async fn next_attempt(requests: &Receiver<Attempt>) -> Attempt {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("provider attempt should be scheduled")
        .expect("test backend remains open")
}

pub async fn wait_for(
    events: &Receiver<EngineEvent>,
    condition: impl Fn(&SessionSnapshot) -> bool,
) -> SessionSnapshot {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(session) = follow(events.recv().await.expect("worker stays open"))
                && condition(&session)
            {
                return session;
            }
        }
    })
    .await
    .expect("expected session transition should occur")
}

pub async fn complete(attempt: &Attempt, text: &str) {
    attempt
        .output
        .send(Ok(StreamEvent::TextDelta(text.to_owned())))
        .await
        .expect("active stream accepts text");
    attempt
        .output
        .send(Ok(StreamEvent::Completed))
        .await
        .expect("active stream accepts terminal event");
}

/// Follows engine events the way the app does and returns the conversation's state
/// after `event`: a snapshot replaces it and streamed text is appended to it.
///
/// Session IDs are unique, so tests running at once never share an entry. Streamed
/// text whose snapshot was never followed is skipped.
pub fn follow(event: EngineEvent) -> Option<SessionSnapshot> {
    static LATEST: OnceLock<Mutex<HashMap<SessionId, SessionSnapshot>>> = OnceLock::new();
    let mut latest = LATEST
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    match event {
        EngineEvent::SessionChanged(session) => {
            latest.insert(session.id, session.clone());

            Some(session)
        }
        EngineEvent::ReplyStreamed {
            session,
            run,
            from,
            text,
        } => {
            let snapshot = latest.get_mut(&session)?;

            snapshot
                .append_streamed(run, from, &text)
                .then(|| snapshot.clone())
        }
        EngineEvent::ReplyStatus { .. }
        | EngineEvent::SessionDeleted(_)
        | EngineEvent::StorageFailed(_) => None,
    }
}
