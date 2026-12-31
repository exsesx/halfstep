//! Schema migration and storage-shape fixtures, built only in temporary databases.

pub mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatError, ChatRequest, FailureKind,
    MessageStatus, RunStatus, SessionSummary,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use support::{TestDb, legacy_pin, seed_legacy_state};
use tokio::runtime::Handle;

/// The exact version 1 schema, kept here because the application no longer creates it.
const SCHEMA_V1: &str = "PRAGMA journal_mode = WAL;
     PRAGMA synchronous = FULL;
     PRAGMA foreign_keys = ON;
     CREATE TABLE IF NOT EXISTS sessions (
         id TEXT PRIMARY KEY,
         updated_at_ms INTEGER NOT NULL,
         snapshot TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS events (
         sequence INTEGER PRIMARY KEY AUTOINCREMENT,
         session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
         payload TEXT NOT NULL
     );
     PRAGMA user_version = 1;";

/// The schema this build writes; bump with each migration.
const CURRENT_SCHEMA: i64 = 9;

fn populate_v2(database: &TestDb) -> Connection {
    populate_v1(database);
    let connection = database.connect();
    connection
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN title TEXT NOT NULL DEFAULT '';
             ALTER TABLE sessions ADD COLUMN paused INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE sessions ADD COLUMN pending_count INTEGER NOT NULL DEFAULT 0;
             CREATE INDEX events_by_session ON events(session_id, sequence);
             PRAGMA user_version = 2;",
        )
        .expect("construct version 2 fixture");

    for session in legacy_sessions() {
        connection
            .execute(
                "UPDATE sessions SET title = ?2, paused = ?3, pending_count = ?4 WHERE id = ?1",
                params![
                    session["id"].as_str(),
                    session["title"].as_str(),
                    session["paused"].as_bool(),
                    i64::try_from(session["pending"].as_array().unwrap().len()).unwrap()
                ],
            )
            .unwrap();
    }

    connection
}

#[tokio::test]
async fn version_two_migration_backfills_the_journal_position_per_session() {
    const EMPTY: &str = "00000000-0000-4000-8000-00000000000d";

    let database = TestDb::new();
    let connection = populate_v2(&database);
    let mut empty = snapshot(
        EMPTY,
        "Empty",
        1_000,
        false,
        json!([]),
        json!([]),
        json!([]),
    );
    empty["working_state"] = json!([]);
    connection
        .execute(
            "INSERT INTO sessions (id, updated_at_ms, snapshot, title)
             VALUES (?1, 1000, ?2, 'Empty')",
            params![EMPTY, empty.to_string()],
        )
        .expect("add a session with no journal");
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.unwrap();
    let waiting = summary(&summaries, WAITING);
    let crashed = engine
        .session(summary(&summaries, CRASHED).id)
        .await
        .unwrap();
    engine.shutdown().await.unwrap();

    assert_eq!(user_version(&connection), CURRENT_SCHEMA);
    assert_eq!(summary(&summaries, DONE).title, "Finished conversation");
    assert_eq!(summary(&summaries, EMPTY).message_count, 0);
    assert!(waiting.paused);
    assert_eq!(waiting.pending_count, 2);
    assert_eq!(crashed.runs[0].status, RunStatus::Interrupted);
    assert_eq!(crashed.messages[1].content, "Checkpointed partial");
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);

    for (id, expected) in [(DONE, 2), (WAITING, 4), (EMPTY, 0)] {
        let position: i64 = connection
            .query_row(
                "SELECT projected_sequence FROM sessions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(position, expected, "journal position for {id}");
    }
}

#[tokio::test]
async fn version_three_migration_retains_ids_snapshots_and_unprojected_text() {
    let database = TestDb::new();
    let connection = populate_v2(&database);
    connection.execute_batch(
        "ALTER TABLE sessions ADD COLUMN projected_sequence INTEGER NOT NULL DEFAULT 0;
         UPDATE sessions SET projected_sequence = (SELECT MAX(sequence) FROM events WHERE session_id = sessions.id);
         PRAGMA user_version = 3;",
    ).expect("construct exact version 3 fixture");
    let delta = json!({"kind": "output_delta", "run_id": "22000000-0000-4000-8000-000000000001", "text": " plus unprojected delta"}).to_string();
    connection
        .execute(
            "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
            params![CRASHED, delta],
        )
        .unwrap();
    let absorbed = json!({"kind": "output_delta", "run_id": "20000000-0000-4000-8000-000000000001", "text": "Answer"}).to_string();
    connection
        .execute(
            "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
            params![DONE, absorbed],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE sessions SET projected_sequence = last_insert_rowid() WHERE id = ?1",
            [DONE],
        )
        .unwrap();
    let completed_before: Value = connection
        .query_row(
            "SELECT snapshot FROM sessions WHERE id = ?1",
            [DONE],
            |row| row.get::<_, String>(0),
        )
        .map(|text| serde_json::from_str(&text).expect("JSON"))
        .unwrap();
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.unwrap();
    let recovered = engine
        .session(summary(&summaries, CRASHED).id)
        .await
        .unwrap();

    assert_eq!(user_version(&connection), CURRENT_SCHEMA);
    assert_eq!(summaries.len(), 3);
    assert_eq!(recovered.id.to_string(), CRASHED);
    assert_eq!(
        recovered.messages[1].content,
        "Checkpointed partial plus unprojected delta"
    );
    assert_eq!(recovered.runs[0].status, RunStatus::Interrupted);
    assert!(
        recovered
            .messages
            .iter()
            .all(|message| message.images.is_empty())
    );
    assert_eq!(recovered.runs[0].context.image_count, 0);
    let completed_after = stored_snapshot(&connection, DONE);
    assert_eq!(
        completed_after["messages"], completed_before["messages"],
        "completed text history is not rewritten"
    );
    let deltas: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE json_extract(payload, '$.kind') = 'output_delta'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        deltas, 0,
        "migration deletes the absorbed delta and recovery absorbs the replayed one"
    );
    let image_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM images", [], |row| row.get(0))
        .unwrap();
    assert_eq!(image_count, 0);
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
    engine.shutdown().await.unwrap();
}

#[test]
fn a_panicking_test_leaves_no_database_or_sidecars() {
    let database = TestDb::new();
    let directory = database.directory().to_owned();
    let connection = database.connect();
    connection
        .execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE fixture (value TEXT);")
        .expect("start a WAL database");
    assert!(database.0.with_extension("sqlite-wal").exists());

    let result = std::panic::catch_unwind(move || {
        let _database = database;
        panic!("interrupted fixture");
    });

    assert!(result.is_err());
    assert!(!directory.exists());
    drop(connection);
}

#[tokio::test]
async fn shutdown_closes_the_database_before_it_returns() {
    let database = TestDb::new();
    let backend = Arc::new(CountingBackend::default());
    let wal = PathBuf::from(format!("{}-wal", database.0.display()));
    let shm = PathBuf::from(format!("{}-shm", database.0.display()));

    let engine = open(&database, &backend).await;
    engine
        .create_session("Before quit".to_owned())
        .await
        .expect("write one session");
    assert!(wal.exists(), "an open WAL database keeps its log beside it");

    engine.shutdown().await.expect("shutdown");

    // The app exits right after shutdown, so the close and its checkpoint must
    // already be done: SQLite removes the sidecars when the last connection closes.
    assert!(
        !wal.exists(),
        "shutdown returned before the WAL was checkpointed"
    );
    assert!(
        !shm.exists(),
        "shutdown returned before the connection closed"
    );
    assert!(matches!(
        engine.list_sessions().await,
        Err(ChatError::Closed)
    ));
}

const DONE: &str = "00000000-0000-4000-8000-00000000000a";
const WAITING: &str = "00000000-0000-4000-8000-00000000000b";
const CRASHED: &str = "00000000-0000-4000-8000-00000000000c";

/// Counts provider attempts; migration and recovery must never start one.
#[derive(Default)]
struct CountingBackend(AtomicUsize);

impl Backend for CountingBackend {
    fn stream(&self, _request: ChatRequest) -> BackendFuture<'_> {
        self.0.fetch_add(1, Ordering::Relaxed);

        Box::pin(async {
            Err(BackendError::new(
                FailureKind::Other,
                "fixture backend never streams",
            ))
        })
    }
}

fn selection() -> Value {
    // Written before account binding existed, so `account_id` is absent.
    json!({"provider": "OpenAi", "model": "legacy-model"})
}

fn manifest() -> Value {
    json!({
        "message_ids": [],
        "working_state_sources": [],
        "utf8_bytes": 0,
        "budget_bytes": 131072,
        "resumed_partial": false
    })
}

fn message(id: &str, role: &str, content: &str, status: &str, run_id: Option<&str>) -> Value {
    json!({
        "id": id,
        "role": role,
        "content": content,
        "status": status,
        "created_at_ms": 1_000,
        "run_id": run_id
    })
}

fn run(id: &str, input: &str, assistant: &str, status: &str, error: Option<&str>) -> Value {
    json!({
        "id": id,
        "input_id": input,
        "assistant_id": assistant,
        "selection": selection(),
        "status": status,
        "error": error,
        "context": manifest()
    })
}

fn snapshot(
    id: &str,
    title: &str,
    updated_at_ms: u64,
    paused: bool,
    messages: Value,
    pending: Value,
    runs: Value,
) -> Value {
    json!({
        "id": id,
        "title": title,
        "created_at_ms": 1_000,
        "updated_at_ms": updated_at_ms,
        "paused": paused,
        "last_error": null,
        "messages": messages,
        "pending": pending,
        "runs": runs,
        "working_state": [{
            "kind": "Pin",
            "source_message_id": "10000000-0000-4000-8000-000000000001",
            "content": "Pinned legacy fact"
        }]
    })
}

/// Three version 1 sessions: complete, paused with a queue, and mid-stream at a crash.
fn legacy_sessions() -> Vec<Value> {
    vec![
        snapshot(
            DONE,
            "Finished conversation",
            3_000,
            false,
            json!([
                message(
                    "10000000-0000-4000-8000-000000000001",
                    "User",
                    "Question",
                    "Complete",
                    None
                ),
                message(
                    "10000000-0000-4000-8000-000000000002",
                    "Assistant",
                    "Answer",
                    "Complete",
                    Some("20000000-0000-4000-8000-000000000001"),
                ),
            ]),
            json!([]),
            json!([run(
                "20000000-0000-4000-8000-000000000001",
                "10000000-0000-4000-8000-000000000001",
                "10000000-0000-4000-8000-000000000002",
                "Complete",
                None,
            )]),
        ),
        snapshot(
            WAITING,
            "Paused queue",
            2_000,
            true,
            json!([
                message(
                    "11000000-0000-4000-8000-000000000001",
                    "User",
                    "First",
                    "Complete",
                    None
                ),
                message(
                    "11000000-0000-4000-8000-000000000002",
                    "Assistant",
                    "Failed partial",
                    "Failed",
                    Some("21000000-0000-4000-8000-000000000001"),
                ),
                message(
                    "11000000-0000-4000-8000-000000000003",
                    "User",
                    "Second",
                    "Complete",
                    None
                ),
            ]),
            json!([
                {"message_id": "11000000-0000-4000-8000-000000000001", "selection": selection()},
                {"message_id": "11000000-0000-4000-8000-000000000003", "selection": selection()},
            ]),
            json!([run(
                "21000000-0000-4000-8000-000000000001",
                "11000000-0000-4000-8000-000000000001",
                "11000000-0000-4000-8000-000000000002",
                "Failed",
                Some("The provider is temporarily unavailable. Try again later."),
            )]),
        ),
        snapshot(
            CRASHED,
            "Interrupted stream",
            1_000,
            false,
            json!([
                message(
                    "12000000-0000-4000-8000-000000000001",
                    "User",
                    "Stream",
                    "Complete",
                    None
                ),
                message(
                    "12000000-0000-4000-8000-000000000002",
                    "Assistant",
                    "Checkpointed partial",
                    "Streaming",
                    Some("22000000-0000-4000-8000-000000000001"),
                ),
            ]),
            json!([
                {"message_id": "12000000-0000-4000-8000-000000000001", "selection": selection()},
            ]),
            json!([run(
                "22000000-0000-4000-8000-000000000001",
                "12000000-0000-4000-8000-000000000001",
                "12000000-0000-4000-8000-000000000002",
                "Running",
                None,
            )]),
        ),
    ]
}

/// Writes the legacy sessions and two journal rows each, as version 1 would have.
fn populate_v1(database: &TestDb) {
    let connection = database.connect();
    connection
        .execute_batch(SCHEMA_V1)
        .expect("create version 1 schema");

    for session in legacy_sessions() {
        let id = session["id"].as_str().expect("fixture id");
        connection
            .execute(
                "INSERT INTO sessions (id, updated_at_ms, snapshot) VALUES (?1, ?2, ?3)",
                params![id, session["updated_at_ms"].as_i64(), session.to_string()],
            )
            .expect("insert legacy snapshot");

        for payload in [json!({"kind": "created"}), json!({"kind": "accepted"})] {
            connection
                .execute(
                    "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
                    params![id, payload.to_string()],
                )
                .expect("insert legacy journal row");
        }
    }
}

/// A session's stored snapshot at the current version, decoded without the
/// application's types.
fn stored_snapshot(connection: &Connection, id: &str) -> Value {
    let text: String = connection
        .query_row(
            "SELECT snapshot FROM snapshots WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("read stored snapshot");

    serde_json::from_str(&text).expect("stored snapshot is JSON")
}

fn stored_journal(connection: &Connection, id: &str) -> Vec<Value> {
    let mut statement = connection
        .prepare("SELECT payload FROM events WHERE session_id = ?1 ORDER BY sequence")
        .expect("prepare journal query");

    statement
        .query_map([id], |row| row.get::<_, String>(0))
        .expect("read journal")
        .map(|payload| serde_json::from_str(&payload.expect("payload")).expect("journal JSON"))
        .collect()
}

fn user_version(connection: &Connection) -> i64 {
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read schema version")
}

fn journal_lengths(connection: &Connection) -> Vec<(String, i64)> {
    let mut statement = connection
        .prepare("SELECT session_id, COUNT(*) FROM events GROUP BY session_id ORDER BY session_id")
        .expect("prepare journal count");

    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("count journal")
        .collect::<Result<_, _>>()
        .expect("read journal counts")
}

fn columns(connection: &Connection) -> Vec<String> {
    let mut statement = connection
        .prepare("SELECT name FROM pragma_table_info('sessions') ORDER BY cid")
        .expect("prepare column listing");

    statement
        .query_map([], |row| row.get(0))
        .expect("list columns")
        .collect::<Result<_, _>>()
        .expect("read columns")
}

fn summary(summaries: &[SessionSummary], id: &str) -> SessionSummary {
    summaries
        .iter()
        .find(|summary| summary.id.to_string() == id)
        .cloned()
        .unwrap_or_else(|| panic!("session {id} is listed in {summaries:?}"))
}

async fn open(database: &TestDb, backend: &Arc<CountingBackend>) -> ChatEngine {
    let backend: Arc<dyn Backend> = backend.clone();

    ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open migrated storage")
}

fn pinned(source: &Value, content: &str) -> Value {
    json!({
        "kind": "pinned",
        "record": {"kind": "Pin", "source_message_id": source, "content": content}
    })
}

/// Replaces a version 1 session's snapshot and journal.
fn rewrite_v1(connection: &Connection, session: &Value, journal: &[Value]) {
    let id = session["id"].as_str().expect("fixture id");
    connection
        .execute(
            "UPDATE sessions SET snapshot = ?2 WHERE id = ?1",
            params![id, session.to_string()],
        )
        .expect("rewrite legacy snapshot");
    connection
        .execute("DELETE FROM events WHERE session_id = ?1", [id])
        .expect("clear legacy journal");

    for event in journal {
        connection
            .execute(
                "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
                params![id, event.to_string()],
            )
            .expect("insert legacy journal row");
    }
}

async fn legacy_pin_and_title_history(database: &TestDb, backend: &Arc<CountingBackend>) {
    populate_v1(database);
    let engine = open(database, backend).await;
    engine.shutdown().await.expect("close migrated fixture");

    let connection = database.connect();
    let session = stored_snapshot(&connection, DONE);
    let source = &session["messages"][0]["id"];
    let other = &session["messages"][1]["id"];
    let history = [
        json!({"kind": "accepted", "message": session["messages"][0], "title": "Question"}),
        json!({"kind": "dequeued", "message_id": other, "title": "Legacy fallback"}),
        json!({"kind": "edited", "message_id": source, "content": "Question", "title": "Edited title"}),
        json!({"kind": "title_set", "title": "Old name", "edited": true}),
        json!({"kind": "title_set", "title": session["title"], "edited": false}),
        pinned(source, "Replaced pin"),
        pinned(other, "Removed pin"),
        json!({"kind": "unpinned", "source_message_id": other}),
        json!({"kind": "pinned", "record": session["working_state"][0]}),
        json!({
            "kind": "pinned",
            "record": {"kind": "Correction", "source_message_id": source, "content": "Correction"}
        }),
    ];

    for id in [DONE, WAITING] {
        for event in &history {
            connection
                .execute(
                    "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
                    params![id, event.to_string()],
                )
                .expect("seed old journal");
        }

        connection
            .execute(
                "UPDATE sessions SET projected_sequence = last_insert_rowid() WHERE id = ?1",
                [id],
            )
            .expect("project fixture events");
    }
}

fn fixture_event<'a>(journal: &'a mut [Value], path: &str, text: &str) -> &'a mut Value {
    journal
        .iter_mut()
        .find(|event| event.pointer(path).is_some_and(|value| value == text))
        .unwrap_or_else(|| panic!("missing fixture value {text} at {path}"))
}

fn expect_blanked(journal: &mut [Value], path: &str, text: &str) {
    let event = fixture_event(journal, path, text);
    *event.pointer_mut(path).unwrap() = json!("");
    event["superseded"] = json!(true);
}

fn expect_replaced_titles(journal: &mut [Value]) {
    for title in ["Question", "Legacy fallback", "Edited title"] {
        let event = fixture_event(journal, "/title", title);
        event.as_object_mut().unwrap().remove("title");
    }
    expect_blanked(journal, "/title", "Old name");
}

#[tokio::test]
async fn legacy_pin_and_title_exports_hide_replaced_text_without_rewriting_history() {
    let database = TestDb::new();
    let backend = Arc::new(CountingBackend::default());
    legacy_pin_and_title_history(&database, &backend).await;
    let connection = database.connect();
    let before = stored_journal(&connection, DONE);
    let engine = open(&database, &backend).await;
    let id = summary(&engine.list_sessions().await.unwrap(), DONE).id;

    let export: Value = serde_json::from_str(&engine.export_session(id).await.unwrap()).unwrap();
    assert_eq!(export["schema_version"], 5);
    assert_eq!(user_version(&connection), CURRENT_SCHEMA);
    assert_eq!(stored_journal(&connection, DONE), before);

    let mut expected = before;
    expect_replaced_titles(&mut expected);
    expect_blanked(&mut expected, "/record/content", "Replaced pin");
    expect_blanked(&mut expected, "/record/content", "Removed pin");

    assert_eq!(export["journal"], json!(expected));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn exports_keep_every_active_legacy_duplicate_pin_and_hide_replaced_ones() {
    let database = TestDb::new();
    populate_v1(&database);
    let connection = database.connect();
    let mut session = legacy_sessions().swap_remove(0);
    let source = session["messages"][0]["id"].clone();
    let other = session["messages"][1]["id"].clone();
    let unpinned = |source: &Value| json!({"kind": "unpinned", "source_message_id": source});
    let journal = [
        pinned(&source, "Active twice"),
        pinned(&source, "Replaced"),
        pinned(&source, "Active once"),
        pinned(&source, "Active twice"),
        pinned(&source, "Active twice"),
        pinned(&other, "Pinned again"),
        unpinned(&other),
        pinned(&other, "Active once"),
        pinned(&other, "Pinned again"),
    ];
    let mut active: Vec<_> = [3, 2, 4, 8, 8]
        .map(|index: usize| journal[index]["record"].clone())
        .into();
    active.push(json!({
        "kind": "Correction", "source_message_id": source, "content": "Replaced"
    }));
    session["working_state"] = json!(active);
    rewrite_v1(&connection, &session, &journal);

    let backend = Arc::new(CountingBackend::default());
    let engine = open(&database, &backend).await;
    let id = summary(&engine.list_sessions().await.unwrap(), DONE).id;
    let export: Value = serde_json::from_str(&engine.export_session(id).await.unwrap()).unwrap();

    let mut expected = journal.to_vec();
    for replaced in [0, 1, 5, 7] {
        expected[replaced]["record"]["content"] = json!("");
        expected[replaced]["superseded"] = json!(true);
    }
    assert_eq!(export["session"]["working_state"], json!(active));
    assert_eq!(export["journal"], json!(expected));
    assert_eq!(stored_journal(&connection, DONE), journal);

    let source_id = engine.session(id).await.unwrap().messages[0].id;
    engine.unpin(id, source_id).await.unwrap();
    seed_legacy_state(
        &database,
        engine,
        id,
        vec![legacy_pin(source_id, "Active twice")],
    )
    .await;

    let engine = open(&database, &backend).await;
    let export: Value = serde_json::from_str(&engine.export_session(id).await.unwrap()).unwrap();

    for replaced in [2, 3, 4] {
        expected[replaced]["record"]["content"] = json!("");
        expected[replaced]["superseded"] = json!(true);
    }
    expected.extend([unpinned(&source), pinned(&source, "Active twice")]);
    assert_eq!(export["journal"], json!(expected));
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn withdrawing_the_titling_input_clears_its_title_from_another_inputs_stored_record() {
    let database = TestDb::new();
    populate_v1(&database);
    let connection = database.connect();
    let mut session = legacy_sessions().swap_remove(1);
    session["title"] = json!("First");
    session["runs"] = json!([]);
    session["messages"].as_array_mut().unwrap().remove(1);
    session["working_state"] = json!([]);
    let earlier = "11000000-0000-4000-8000-000000000009";
    let journal = [
        json!({"kind": "created"}),
        json!({"kind": "dequeued", "message_id": earlier, "title": "First"}),
    ];
    rewrite_v1(&connection, &session, &journal);

    let backend = Arc::new(CountingBackend::default());
    let engine = open(&database, &backend).await;
    let id = summary(&engine.list_sessions().await.unwrap(), WAITING).id;
    let first = engine.session(id).await.unwrap().messages[0].id;
    assert_eq!(stored_journal(&connection, WAITING), journal);

    let withdrawn = engine.remove_queued(id, first).await.unwrap();

    assert_eq!(withdrawn.title, "Second");
    assert_eq!(
        stored_journal(&connection, WAITING),
        [
            json!({"kind": "created"}),
            json!({"kind": "dequeued", "message_id": earlier}),
            json!({"kind": "dequeued", "message_id": first}),
        ]
    );
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn pin_and_title_replacements_commit_with_the_snapshot_or_roll_back() {
    let database = TestDb::new();
    let backend = Arc::new(CountingBackend::default());
    legacy_pin_and_title_history(&database, &backend).await;
    let connection = database.connect();
    let engine = open(&database, &backend).await;
    let id = summary(&engine.list_sessions().await.unwrap(), DONE).id;
    let session = engine.session(id).await.unwrap();
    let source = session.messages[0].id;
    let before = stored_journal(&connection, DONE);
    let unrelated = stored_journal(&connection, WAITING);
    let snapshot = stored_snapshot(&connection, DONE);

    connection
        .execute_batch(
            "CREATE TRIGGER refuse_journal BEFORE INSERT ON events
             BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
        )
        .unwrap();
    assert!(matches!(
        engine.unpin(id, source).await,
        Err(ChatError::Storage(_))
    ));
    assert!(matches!(
        engine.rename_session(id, "Failed".into()).await,
        Err(ChatError::Storage(_))
    ));
    assert_eq!(stored_journal(&connection, DONE), before);
    assert_eq!(stored_snapshot(&connection, DONE), snapshot);
    assert_eq!(engine.session(id).await.unwrap(), session);
    connection
        .execute_batch("DROP TRIGGER refuse_journal")
        .unwrap();

    let updated = legacy_pin(source, "Updated pin");
    let mut expected = before;
    expected.push(json!({"kind": "pinned", "record": updated}));
    seed_legacy_state(&database, engine, id, vec![updated]).await;

    let engine = open(&database, &backend).await;
    assert_eq!(stored_journal(&connection, DONE), expected);

    engine.unpin(id, source).await.unwrap();
    expect_blanked(&mut expected, "/record/content", "Replaced pin");
    expect_blanked(&mut expected, "/record/content", "Pinned legacy fact");
    expect_blanked(&mut expected, "/record/content", "Updated pin");
    expected.push(json!({"kind": "unpinned", "source_message_id": source}));
    assert_eq!(stored_journal(&connection, DONE), expected);

    let renamed = engine.rename_session(id, "Current".into()).await.unwrap();
    engine.shutdown().await.unwrap();

    let reopened = open(&database, &backend).await;
    expect_replaced_titles(&mut expected);
    expect_blanked(&mut expected, "/title", &session.title);
    expected.push(json!({"kind": "title_set", "title": "Current", "edited": true}));

    assert_eq!(stored_journal(&connection, DONE), expected);
    assert_eq!(stored_journal(&connection, WAITING), unrelated);
    assert_eq!(reopened.session(id).await.unwrap(), renamed);
    assert_eq!(renamed.messages, session.messages);
    assert!(renamed.working_state.is_empty());
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn populated_v1_migrates_once_and_preserves_identities_queue_and_partial_output() {
    let database = TestDb::new();
    populate_v1(&database);
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let summaries = engine
        .list_sessions()
        .await
        .expect("list migrated sessions");
    let waiting = engine
        .session(summary(&summaries, WAITING).id)
        .await
        .expect("load paused queue");
    let crashed = engine
        .session(summary(&summaries, CRASHED).id)
        .await
        .expect("load interrupted stream");
    let exported: Value = serde_json::from_str(
        &engine
            .export_session(summary(&summaries, DONE).id)
            .await
            .expect("export migrated session"),
    )
    .expect("export is JSON");
    engine.shutdown().await.expect("shutdown first open");

    let ids: Vec<String> = summaries
        .iter()
        .map(|summary| summary.id.to_string())
        .collect();
    assert_eq!(
        ids,
        [DONE, WAITING, CRASHED],
        "newest first, as before migration"
    );
    assert_eq!(summary(&summaries, DONE).title, "Finished conversation");
    assert_eq!(summary(&summaries, DONE).pending_count, 0);
    assert_eq!(
        summary(&summaries, DONE).message_count,
        exported["session"]["messages"]
            .as_array()
            .expect("messages")
            .len(),
        "message counts are backfilled from snapshots"
    );
    assert!(!summary(&summaries, DONE).paused);
    assert_eq!(summary(&summaries, WAITING).pending_count, 2);
    assert!(summary(&summaries, WAITING).paused);
    assert_eq!(summary(&summaries, CRASHED).pending_count, 1);
    assert!(
        summary(&summaries, CRASHED).paused,
        "recovery pauses the interrupted queue and the summary reflects it"
    );

    assert_eq!(waiting.pending.len(), 2);
    assert_eq!(
        waiting.pending[1].message_id.to_string(),
        "11000000-0000-4000-8000-000000000003"
    );
    assert_eq!(waiting.messages[1].content, "Failed partial");
    assert_eq!(waiting.runs[0].status, RunStatus::Failed);
    assert_eq!(waiting.pending[0].selection.account_id, None);
    assert_eq!(
        waiting.runs[0].failure, None,
        "written before typed failures"
    );
    assert_eq!(waiting.last_failure, None);
    assert_eq!(
        waiting.runs[0].error.as_deref(),
        Some("The provider is temporarily unavailable. Try again later.")
    );

    assert_eq!(
        crashed.runs[0].id.to_string(),
        "22000000-0000-4000-8000-000000000001"
    );
    assert_eq!(crashed.runs[0].status, RunStatus::Interrupted);
    assert_eq!(crashed.messages[1].content, "Checkpointed partial");
    assert_eq!(crashed.messages[1].status, MessageStatus::Interrupted);
    assert_eq!(crashed.working_state[0].content, "Pinned legacy fact");

    assert_eq!(exported["session"]["messages"][1]["content"], "Answer");
    assert_eq!(
        exported["journal"].as_array().expect("journal").len(),
        2,
        "legacy journal rows are kept"
    );

    let connection = database.connect();
    assert_eq!(user_version(&connection), CURRENT_SCHEMA);
    assert_eq!(
        journal_lengths(&connection),
        [
            (DONE.to_owned(), 2),
            (WAITING.to_owned(), 2),
            (CRASHED.to_owned(), 3),
        ],
        "only the interrupted stream gains a recovery record"
    );
    assert_eq!(
        backend.0.load(Ordering::Relaxed),
        0,
        "no provider work at open"
    );
}

#[tokio::test]
async fn version_seven_counts_request_messages_instead_of_listing_them() {
    let database = TestDb::new();
    populate_v1(&database);
    let connection = database.connect();
    let mut done = legacy_sessions().swap_remove(0);
    let ids = json!([
        "10000000-0000-4000-8000-000000000001",
        "10000000-0000-4000-8000-000000000002"
    ]);
    done["runs"][0]["context"]["message_ids"] = ids.clone();
    connection
        .execute(
            "UPDATE sessions SET snapshot = ?2 WHERE id = ?1",
            params![DONE, done.to_string()],
        )
        .expect("list two request messages");
    let started = json!({"kind": "run_started", "run": done["runs"][0]});
    connection
        .execute(
            "INSERT INTO events (session_id, payload) VALUES (?1, ?2)",
            params![DONE, started.to_string()],
        )
        .expect("journal the run");
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.expect("list");
    let loaded = engine
        .session(summary(&summaries, DONE).id)
        .await
        .expect("load");
    engine.shutdown().await.expect("shutdown");

    assert_eq!(loaded.runs[0].context.message_count, 2);
    let stored = stored_snapshot(&connection, DONE);
    assert_eq!(stored["runs"][0]["context"]["message_count"], 2);
    assert!(stored["runs"][0]["context"].get("message_ids").is_none());
    assert_eq!(stored["messages"], done["messages"], "messages are kept");
    let journaled: String = connection
        .query_row(
            "SELECT payload FROM events WHERE json_extract(payload, '$.kind') = 'run_started'",
            [],
            |row| row.get(0),
        )
        .expect("read the run record");
    let journaled: Value = serde_json::from_str(&journaled).expect("JSON");
    assert_eq!(journaled["run"]["context"]["message_count"], 2);
    assert!(journaled["run"]["context"].get("message_ids").is_none());
    assert_eq!(journaled["run"]["id"], done["runs"][0]["id"]);
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn version_eight_keeps_snapshots_apart_and_recovers_an_unfinished_summary() {
    let database = TestDb::new();
    populate_v1(&database);
    let connection = database.connect();
    let mut done = legacy_sessions().swap_remove(0);
    done["compacting"] = json!(true);
    connection
        .execute(
            "UPDATE sessions SET snapshot = ?2 WHERE id = ?1",
            params![DONE, done.to_string()],
        )
        .expect("leave a summary marked under way");
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.expect("list");
    let recovered = engine
        .session(summary(&summaries, DONE).id)
        .await
        .expect("load");
    engine.shutdown().await.expect("shutdown");

    assert!(!recovered.compacting, "recovery clears the summary flag");
    assert_eq!(recovered.messages.len(), 2);
    assert!(!columns(&connection).contains(&"snapshot".to_owned()));
    let compacting: i64 = connection
        .query_row(
            "SELECT compacting FROM sessions WHERE id = ?1",
            [DONE],
            |row| row.get(0),
        )
        .expect("read the column");
    assert_eq!(compacting, 0);
    assert_eq!(
        stored_snapshot(&connection, DONE)["messages"],
        done["messages"]
    );
    assert_eq!(
        journal_lengths(&connection),
        [
            (DONE.to_owned(), 3),
            (WAITING.to_owned(), 2),
            (CRASHED.to_owned(), 3),
        ],
        "the summary flag alone makes the conversation unfinished"
    );
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn reopening_a_migrated_store_changes_nothing() {
    let database = TestDb::new();
    populate_v1(&database);
    let backend = Arc::new(CountingBackend::default());

    let first = open(&database, &backend).await;
    let before = first.list_sessions().await.expect("list after migration");
    first.shutdown().await.expect("shutdown first open");
    let journal_before = journal_lengths(&database.connect());

    for _ in 0..2 {
        let reopened = open(&database, &backend).await;
        let after = reopened.list_sessions().await.expect("list after reopen");
        reopened.shutdown().await.expect("shutdown reopen");

        assert_eq!(after, before);
    }

    let connection = database.connect();
    assert_eq!(user_version(&connection), CURRENT_SCHEMA);
    assert_eq!(
        journal_lengths(&connection),
        journal_before,
        "already-paused recovered sessions are not journaled again"
    );
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn chat_context_marks_a_conversation_written_in_before_and_after_migration() {
    let database = TestDb::new();
    let backend = Arc::new(CountingBackend::default());
    let engine = open(&database, &backend).await;
    let with_context = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create");
    let without = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create");
    engine
        .set_chat_context(with_context.id, Some("Postgres migration notes".to_owned()))
        .await
        .expect("save chat context");
    // Snapshot JSON escapes the quotes, so the backfill's text search cannot match.
    engine
        .rename_session(without.id, r#"x "chat_context": y"#.to_owned())
        .await
        .expect("rename");
    let listed = engine.list_sessions().await.expect("list");
    engine.shutdown().await.expect("shutdown");

    let marked = |summaries: &[SessionSummary], id| {
        summaries
            .iter()
            .find(|summary| summary.id == id)
            .expect("listed")
            .has_chat_context
    };
    assert!(marked(&listed, with_context.id));
    assert!(!marked(&listed, without.id));

    database
        .connect()
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN snapshot TEXT NOT NULL DEFAULT '';
             UPDATE sessions SET snapshot =
                 (SELECT snapshot FROM snapshots WHERE session_id = sessions.id);
             DROP TABLE snapshots;
             ALTER TABLE sessions DROP COLUMN compacting;
             ALTER TABLE sessions DROP COLUMN has_chat_context;
             PRAGMA user_version = 5;",
        )
        .expect("downgrade to version 5");
    let reopened = open(&database, &backend).await;
    let migrated = reopened
        .list_sessions()
        .await
        .expect("list after migration");
    reopened.shutdown().await.expect("shutdown");

    assert_eq!(user_version(&database.connect()), CURRENT_SCHEMA);
    assert!(
        marked(&migrated, with_context.id),
        "backfilled from the snapshot"
    );
    assert!(!marked(&migrated, without.id));
}

#[tokio::test]
async fn listing_reads_summary_columns_without_decoding_transcripts() {
    let database = TestDb::new();
    populate_v1(&database);
    let backend = Arc::new(CountingBackend::default());
    open(&database, &backend)
        .await
        .shutdown()
        .await
        .expect("migrate and close");
    database
        .connect()
        .execute(
            "UPDATE snapshots SET snapshot = 'not a transcript' WHERE session_id = ?1",
            [DONE],
        )
        .expect("make one transcript undecodable");

    let engine = open(&database, &backend).await;
    let summaries = engine
        .list_sessions()
        .await
        .expect("listing skips transcripts");
    let loaded = engine.session(summary(&summaries, DONE).id).await;
    engine.shutdown().await.expect("shutdown");

    assert_eq!(summaries.len(), 3);
    assert_eq!(summary(&summaries, DONE).title, "Finished conversation");
    assert!(
        matches!(loaded, Err(ChatError::Serialization(_))),
        "only an explicit load decodes the transcript"
    );
}

#[tokio::test]
async fn an_unreadable_unfinished_conversation_does_not_keep_the_rest_from_opening() {
    let database = TestDb::new();
    populate_v1(&database);
    let backend = Arc::new(CountingBackend::default());
    open(&database, &backend)
        .await
        .shutdown()
        .await
        .expect("migrate and close");
    database
        .connect()
        .execute(
            "UPDATE snapshots SET snapshot = 'not a transcript' WHERE session_id = ?1",
            [WAITING],
        )
        .expect("make the waiting transcript undecodable");

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.expect("list");
    let waiting = engine.session(summary(&summaries, WAITING).id).await;
    let crashed = engine
        .session(summary(&summaries, CRASHED).id)
        .await
        .expect("load the recovered conversation");
    engine.shutdown().await.expect("shutdown");

    assert!(matches!(waiting, Err(ChatError::Serialization(_))));
    assert!(
        crashed
            .runs
            .iter()
            .all(|run| run.status != RunStatus::Running),
        "recovery still finishes the other conversations"
    );
    assert_eq!(backend.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn undecodable_v1_snapshot_rolls_back_the_whole_migration() {
    let database = TestDb::new();
    populate_v1(&database);
    database
        .connect()
        .execute(
            "UPDATE sessions SET snapshot = '{\"truncated\":' WHERE id = ?1",
            [WAITING],
        )
        .expect("corrupt one legacy snapshot");
    let backend = Arc::new(CountingBackend::default());
    let backend_dyn: Arc<dyn Backend> = backend.clone();

    let result = ChatEngine::open(&database.0, backend_dyn, &Handle::current()).await;

    assert!(matches!(result, Err(ChatError::Serialization(_))));
    let connection = database.connect();
    assert_eq!(user_version(&connection), 1, "version is unchanged");
    assert_eq!(
        columns(&connection),
        ["id", "updated_at_ms", "snapshot"],
        "no partial schema change survives"
    );
    assert_eq!(journal_lengths(&connection).len(), 3);
}

#[tokio::test]
async fn half_initialized_version_zero_file_is_completed_without_losing_rows() {
    let database = TestDb::new();
    populate_v1(&database);
    database
        .connect()
        .pragma_update(None, "user_version", 0)
        .expect("simulate setup interrupted before its version was recorded");
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.expect("list");
    engine.shutdown().await.expect("shutdown");

    assert_eq!(summaries.len(), 3);
    assert_eq!(user_version(&database.connect()), CURRENT_SCHEMA);
}

#[tokio::test]
async fn empty_file_is_created_at_the_current_version() {
    let database = TestDb::new();
    let backend = Arc::new(CountingBackend::default());

    let engine = open(&database, &backend).await;
    let session = engine
        .create_session("Fresh".to_owned())
        .await
        .expect("create");
    let summaries = engine.list_sessions().await.expect("list");
    engine.shutdown().await.expect("shutdown");

    assert_eq!(summaries, [summary(&summaries, &session.id.to_string())]);
    assert_eq!(summaries[0].title, "Fresh");
    assert_eq!(user_version(&database.connect()), CURRENT_SCHEMA);
}

#[tokio::test]
async fn storage_errors_report_position_without_quoting_stored_text() {
    let database = TestDb::new();
    populate_v1(&database);
    let backend = Arc::new(CountingBackend::default());
    open(&database, &backend)
        .await
        .shutdown()
        .await
        .expect("migrate and close");
    let mut leaked = legacy_sessions().swap_remove(0);
    leaked["updated_at_ms"] = json!("sk-secret-marker private conversation text");
    database
        .connect()
        .execute(
            "UPDATE snapshots SET snapshot = ?2 WHERE session_id = ?1",
            params![DONE, leaked.to_string()],
        )
        .expect("store a mistyped field holding sensitive text");

    let engine = open(&database, &backend).await;
    let summaries = engine.list_sessions().await.expect("list");
    let error = engine
        .session(summary(&summaries, DONE).id)
        .await
        .expect_err("mistyped snapshot fails to decode");
    engine.shutdown().await.expect("shutdown");

    let rendered = format!("{error} {error:?}");
    assert!(matches!(error, ChatError::Serialization(_)));
    assert!(rendered.contains("line 1"), "position is kept: {rendered}");
    assert!(
        !rendered.contains("secret"),
        "stored text leaked: {rendered}"
    );
    assert!(
        !rendered.contains("private"),
        "stored text leaked: {rendered}"
    );
}
