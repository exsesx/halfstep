//! Opt-in measurements of one long conversation through the real store and worker.
//!
//! ```sh
//! cargo test --release -p halfstep-core --test perf -- --ignored --nocapture
//! ```
//!
//! `HALFSTEP_PERF_TURNS` sets the number of turns (500 by default). Each turn sends
//! about 2 KB and streams about 2 KB back. The fixture model has no practical
//! context limit, so each request includes the full history without a summary.
//!
//! Bytes written per turn are the write-ahead log's growth during the turn. A read
//! transaction held for the turn keeps automatic checkpoints from reusing the log,
//! so its size counts every page the turn wrote.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatRequest, ChatStream, EngineEvent,
    FailureKind, InputMode, ModelSelection, Provider, RequestPurpose, SessionId, StreamEvent,
};
use rusqlite::Connection;
use tokio::runtime::Handle;

const TURN_BYTES: usize = 2 * 1024;
const REPLY_CHUNKS: usize = 16;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("halfstep-perf-{}.sqlite", uuid::Uuid::new_v4())))
    }

    fn wal(&self) -> PathBuf {
        PathBuf::from(format!("{}-wal", self.0.display()))
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.wal());
        let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
    }
}

struct Attempt {
    purpose: RequestPurpose,
    message_count: usize,
    output: Sender<Result<StreamEvent, BackendError>>,
}

struct TestBackend {
    requests: Sender<Attempt>,
}

impl Backend for TestBackend {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        Box::pin(async move {
            let (output, receiver) = async_channel::bounded(REPLY_CHUNKS + 1);
            self.requests
                .send(Attempt {
                    purpose: request.purpose,
                    message_count: request.messages.len(),
                    output,
                })
                .await
                .map_err(|_| BackendError::new(FailureKind::Interrupted, "test closed"))?;
            let stream = futures_util::stream::unfold(receiver, |receiver| async move {
                receiver.recv().await.ok().map(|event| (event, receiver))
            });

            Ok(Box::pin(stream) as ChatStream)
        })
    }

    fn context_window(&self, _selection: &ModelSelection) -> Option<usize> {
        Some(usize::MAX)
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

fn turns() -> usize {
    std::env::var("HALFSTEP_PERF_TURNS")
        .ok()
        .and_then(|turns| turns.parse().ok())
        .unwrap_or(500)
}

fn text(turn: usize, tag: &str) -> String {
    let line = format!("{tag} {turn}: the quick brown fox jumps over the lazy dog. ");

    line.repeat(TURN_BYTES / line.len() + 1)[..TURN_BYTES].to_owned()
}

/// The stored snapshot's size in bytes, wherever this schema keeps it.
fn snapshot_bytes(connection: &Connection, id: SessionId) -> i64 {
    ["snapshots WHERE session_id", "sessions WHERE id"]
        .iter()
        .find_map(|table| {
            connection
                .query_row(
                    &format!("SELECT length(snapshot) FROM {table} = ?1"),
                    [id.to_string()],
                    |row| row.get(0),
                )
                .ok()
        })
        .expect("a stored snapshot")
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

async fn open(database: &TestDb) -> (ChatEngine, Receiver<Attempt>, Receiver<EngineEvent>) {
    let (requests, attempts) = async_channel::bounded(1);
    let engine = ChatEngine::open(
        &database.0,
        Arc::new(TestBackend { requests }),
        &Handle::current(),
    )
    .await
    .expect("open fixture storage");
    let events = engine.subscribe().await.expect("subscribe");

    (engine, attempts, events)
}

/// Waits until the conversation has nothing running or waiting.
async fn settled(events: &Receiver<EngineEvent>, id: SessionId) {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(60), events.recv())
            .await
            .expect("the turn finishes")
            .expect("events stay open");

        if let EngineEvent::SessionChanged(session) = event
            && session.id == id
            && session.pending.is_empty()
            && !session.is_running()
        {
            return;
        }
    }
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

fn report(label: &str, values: &[f64], unit: &str) {
    let window = values.len().min(50);
    let first = mean(&values[..window]);
    let last = mean(&values[values.len() - window..]);
    println!(
        "{label:<34} first {window}: {first:>12.1} {unit}   last {window}: {last:>12.1} {unit}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement; run with --ignored --nocapture, preferably with --release"]
async fn long_conversation() {
    let database = TestDb::new();
    let turns = turns();
    let (engine, attempts, events) = open(&database).await;
    let id = engine
        .create_session("Perf".to_owned())
        .await
        .expect("create")
        .id;
    let observer = Connection::open(&database.0).expect("observer connection");
    let mut latencies = Vec::with_capacity(turns);
    let mut written = Vec::with_capacity(turns);
    let mut replies = Vec::with_capacity(turns);
    let started = Instant::now();

    for turn in 0..turns {
        observer
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("truncate the log");
        observer
            .execute_batch("BEGIN; SELECT count(*) FROM sessions;")
            .expect("hold a read transaction");

        let submitted = Instant::now();
        engine
            .submit(id, text(turn, "question"), InputMode::Queue, model())
            .await
            .expect("submit");
        let attempt = tokio::time::timeout(Duration::from_secs(60), attempts.recv())
            .await
            .expect("the request starts")
            .expect("the backend is asked");
        latencies.push(submitted.elapsed().as_secs_f64() * 1_000.);

        assert_eq!(attempt.purpose, RequestPurpose::Reply, "turn {turn}");
        assert_eq!(attempt.message_count, 2 * turn + 1, "expected full history");

        let reply = text(turn, "answer");
        let chunk = reply.len() / REPLY_CHUNKS;
        let streaming = Instant::now();

        for part in reply.as_bytes().chunks(chunk) {
            let part = std::str::from_utf8(part).expect("ASCII").to_owned();
            attempt
                .output
                .send(Ok(StreamEvent::TextDelta(part)))
                .await
                .expect("stream");
        }

        attempt
            .output
            .send(Ok(StreamEvent::Completed {
                finish_reason: Some("stop".to_owned()),
            }))
            .await
            .expect("complete");
        settled(&events, id).await;
        replies.push(streaming.elapsed().as_secs_f64() * 1_000.);

        written.push(file_len(&database.wal()) as f64 / 1_024.);
        observer.execute_batch("COMMIT;").expect("release");
    }

    let elapsed = started.elapsed();
    let snapshot = snapshot_bytes(&observer, id);

    let listed = Instant::now();
    engine.list_sessions().await.expect("list");
    let list_ms = listed.elapsed().as_secs_f64() * 1_000.;

    let loaded = Instant::now();
    engine.session(id).await.expect("load");
    let load_ms = loaded.elapsed().as_secs_f64() * 1_000.;

    let exporting = engine.clone();
    let export = tokio::spawn(async move {
        let started = Instant::now();
        let json = exporting.export_session(id).await.expect("export");

        (started.elapsed().as_secs_f64() * 1_000., json.len())
    });
    tokio::time::sleep(Duration::from_millis(1)).await;
    let during = Instant::now();
    engine.list_sessions().await.expect("list during export");
    let during_export_ms = during.elapsed().as_secs_f64() * 1_000.;
    let (export_ms, export_bytes) = export.await.expect("export task");

    engine.shutdown().await.expect("shutdown");
    drop(observer);

    let reopened = Instant::now();
    let (engine, _attempts, _events) = open(&database).await;
    let reopen_ms = reopened.elapsed().as_secs_f64() * 1_000.;
    let cold = Instant::now();
    engine.session(id).await.expect("cold load");
    let cold_load_ms = cold.elapsed().as_secs_f64() * 1_000.;
    engine.shutdown().await.expect("shutdown");

    println!("turns: {turns}, total {:.1} s", elapsed.as_secs_f64());
    println!("final snapshot: {:.1} KiB", snapshot as f64 / 1_024.);
    report("submit to backend request", &latencies, "ms");
    report("reply stream to saved", &replies, "ms");
    report("log bytes written per turn", &written, "KiB");
    println!(
        "database file: {:.1} KiB",
        file_len(&database.0) as f64 / 1_024.
    );
    println!("list: {list_ms:.2} ms, warm load: {load_ms:.2} ms");
    println!(
        "export: {export_ms:.1} ms ({:.1} KiB); list during export: {during_export_ms:.2} ms",
        export_bytes as f64 / 1_024.
    );
    println!("reopen with recovery: {reopen_ms:.2} ms, cold load: {cold_load_ms:.2} ms");
}
