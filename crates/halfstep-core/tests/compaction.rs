pub mod support;

use std::sync::Arc;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatRequest, DEFAULT_COMPACT_AT_PERCENT,
    EngineConfig, EngineEvent, EngineSettings, FailureKind, InputMode, ModelEffort, ModelSelection,
    ReasoningEffort, RequestPurpose, RunStatus, SessionId, SessionSnapshot, StreamEvent,
};
use support::{Attempt, TestDb, model};
use tokio::runtime::Handle;

/// Small enough that a few kilobyte-sized turns overflow it.
const BUDGET: usize = 8 * 1024;

impl Attempt {
    fn summarizing(&self) -> bool {
        self.request.purpose == RequestPurpose::Summary
    }

    fn sends(&self, text: &str) -> bool {
        self.request
            .messages
            .iter()
            .any(|message| message.content.contains(text))
    }

    async fn reply(&self, text: &str) {
        support::complete(self, text).await;
    }
}

struct TestBackend {
    requests: Sender<Attempt>,
    window: Option<usize>,
}

impl Backend for TestBackend {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        support::stream(&self.requests, request)
    }

    fn context_window(&self, _selection: &ModelSelection) -> Option<usize> {
        self.window
    }
}

/// How a fixture bounds its requests.
enum Limit {
    /// An explicit engine cap of [`BUDGET`] bytes over an unknown model window.
    Capped,
    /// No engine cap; the backend reports this many input tokens for the model.
    ModelWindow(usize),
}

struct Fixture {
    engine: ChatEngine,
    requests: Receiver<Attempt>,
    events: Receiver<EngineEvent>,
    session: SessionId,
}

impl Fixture {
    async fn open(database: &TestDb) -> Self {
        Self::open_with(database, Limit::Capped).await
    }

    async fn open_with(database: &TestDb, limit: Limit) -> Self {
        let (requests, receiver) = async_channel::bounded(8);
        let (cap, window) = match limit {
            Limit::Capped => (Some(BUDGET), None),
            Limit::ModelWindow(tokens) => (None, Some(tokens)),
        };
        let engine = ChatEngine::open_with_config(
            &database.0,
            Arc::new(TestBackend { requests, window }),
            &Handle::current(),
            EngineConfig {
                context_budget_bytes: cap,
                ..EngineConfig::default()
            },
        )
        .await
        .expect("open fixture storage");
        let events = engine.subscribe().await.expect("subscribe");
        let session = engine
            .create_session("Compaction".to_owned())
            .await
            .expect("create session")
            .id;

        Self {
            engine,
            requests: receiver,
            events,
            session,
        }
    }

    async fn send(&self, text: &str, mode: InputMode) {
        self.engine
            .submit(self.session, text.to_owned(), mode, model())
            .await
            .expect("accept input");
    }

    async fn attempt(&self) -> Attempt {
        support::next_attempt(&self.requests).await
    }

    async fn wait_for(&self, condition: impl Fn(&SessionSnapshot) -> bool) -> SessionSnapshot {
        support::wait_for(&self.events, |session| {
            session.id == self.session && condition(session)
        })
        .await
    }

    /// Sends four kilobyte-sized turns; the fifth input no longer fits verbatim.
    async fn fill(&self) {
        for turn in 1..=4 {
            self.send(&turn_text("question", turn), InputMode::Queue)
                .await;
            let attempt = self.attempt().await;
            assert!(!attempt.summarizing(), "turn {turn} still fits");
            attempt.reply(&turn_text("answer", turn)).await;
            self.wait_for(|state| state.pending.is_empty()).await;
        }

        self.send(&turn_text("question", 5), InputMode::Queue).await;
    }
}

fn turn_text(kind: &str, turn: usize) -> String {
    format!("{kind}-{turn} {}", "x".repeat(1_000))
}

#[tokio::test]
async fn overflowing_context_summarizes_the_oldest_exchanges_instead_of_pausing() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let before = fixture
        .engine
        .session(fixture.session)
        .await
        .expect("load")
        .context_usage(None, DEFAULT_COMPACT_AT_PERCENT, "");

    let summarizing = fixture.attempt().await;
    assert!(summarizing.summarizing());
    assert!(summarizing.sends("question-1") && summarizing.sends("answer-3"));
    assert!(
        !summarizing.sends("answer-4"),
        "the most recent exchange stays verbatim"
    );
    assert!(fixture.wait_for(|state| state.compacting).await.compacting);
    summarizing
        .reply("SUMMARY-MARKER: turns one to three")
        .await;

    let reply = fixture.attempt().await;
    assert!(!reply.summarizing());
    assert!(reply.sends("SUMMARY-MARKER"));
    assert!(reply.sends("answer-4") && reply.sends("question-5"));
    assert!(
        !reply.sends("question-1"),
        "summarized turns are not resent"
    );
    reply.reply(&turn_text("answer", 5)).await;
    let finished = fixture.wait_for(|state| state.pending.is_empty()).await;

    assert!(!finished.paused && !finished.compacting);
    assert_eq!(finished.compactions.len(), 1);
    assert_eq!(
        finished.compactions[0].through_run, finished.runs[2].id,
        "the summary covers the first three runs"
    );
    assert_eq!(finished.messages.len(), 10, "history keeps every message");
    assert_eq!(
        finished.runs[4].context.summarized_through,
        Some(finished.runs[2].id)
    );
    let after = finished.context_usage(None, DEFAULT_COMPACT_AT_PERCENT, "");
    assert!(after.summarized);
    assert!(
        after.estimated_tokens < before.estimated_tokens,
        "{after:?} vs {before:?}"
    );
    fixture.engine.shutdown().await.expect("shutdown");
    drop(fixture);

    let reopened = Fixture::open(&database).await;
    let restored = reopened
        .engine
        .session(finished.id)
        .await
        .expect("reload compacted session");
    assert_eq!(restored.compactions, finished.compactions);
    reopened.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stopping_a_summary_pauses_and_resume_writes_it_again() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let first = fixture.attempt().await;
    assert!(first.summarizing());

    let stopped = fixture
        .engine
        .stop(fixture.session)
        .await
        .expect("stop summary");

    assert!(stopped.paused && !stopped.compacting);
    assert!(stopped.compactions.is_empty());
    assert_eq!(stopped.pending.len(), 1, "the input stays queued");

    fixture
        .engine
        .resume(fixture.session)
        .await
        .expect("resume");
    let second = fixture.attempt().await;
    assert!(second.summarizing());
    second.reply("FRESH SUMMARY").await;
    let reply = fixture.attempt().await;

    assert!(reply.sends("FRESH SUMMARY"));
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_refused_summary_write_interrupts_the_reply_before_inference() {
    refuse_summary_write(false).await;
}

#[tokio::test]
async fn a_held_edit_cannot_mask_a_refused_summary_write() {
    refuse_summary_write(true).await;
}

async fn refuse_summary_write(hold: bool) {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let summary = fixture.attempt().await;
    assert!(summary.summarizing());
    let queued = fixture.wait_for(|state| state.compacting).await.pending[0].message_id;
    if hold {
        fixture
            .engine
            .hold_pending(fixture.session, queued)
            .await
            .unwrap();
    }

    let unread = fixture.engine.subscribe().await.expect("reply status");
    let connection = rusqlite::Connection::open(&database.0).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER refuse_summary BEFORE INSERT ON events
         WHEN json_extract(NEW.payload, '$.kind') = 'compacted'
         BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
        )
        .unwrap();

    summary.reply("Summary").await;
    let kept = fixture.wait_for(|session| session.paused).await;
    assert_eq!(kept.compactions.len(), 1);
    assert_eq!(kept.pending.len(), 1);
    assert!(fixture.requests.is_empty());
    connection
        .execute_batch("DROP TRIGGER refuse_summary")
        .unwrap();

    if hold {
        fixture
            .engine
            .release_pending(fixture.session, queued)
            .await
            .unwrap();
        let released = fixture.engine.session(fixture.session).await.unwrap();
        assert!(
            released.paused,
            "ending the edit does not resume a storage pause"
        );
    }

    fixture
        .engine
        .shutdown()
        .await
        .expect("save retained summary");
    assert_eq!(
        std::iter::from_fn(|| unread.try_recv().ok()).find_map(|event| match event {
            EngineEvent::ReplyStatus { status, .. } => Some(status),
            _ => None,
        }),
        Some(RunStatus::Interrupted)
    );
}

#[tokio::test]
async fn failed_summary_pauses_with_an_actionable_error_and_unchanged_history() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    let events = fixture.engine.subscribe().await.expect("reply status");
    fixture.fill().await;
    let summarizing = fixture.attempt().await;
    let status = || {
        std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
            EngineEvent::ReplyStatus { status, .. } => Some(status),
            _ => None,
        })
    };
    assert_eq!(status(), Some(RunStatus::Running));

    summarizing
        .output
        .send(Err(BackendError::new(
            FailureKind::UsageLimit,
            "Usage limit reached.",
        )))
        .await
        .expect("send failure");
    let failed = fixture.wait_for(|state| state.last_error.is_some()).await;

    assert!(failed.paused && !failed.compacting);
    assert!(failed.compactions.is_empty());
    assert_eq!(failed.pending.len(), 1);
    assert_eq!(
        failed.messages.len(),
        9,
        "no assistant placeholder was added"
    );
    let error = failed.last_error.expect("error text");
    assert!(
        error.contains("could not summarize earlier messages"),
        "{error}"
    );
    assert!(error.contains("Usage limit reached."), "{error}");
    assert_eq!(
        failed.last_failure.map(|failure| failure.kind),
        Some(FailureKind::UsageLimit)
    );
    fixture.engine.shutdown().await.expect("shutdown");
    assert_eq!(status(), Some(RunStatus::Failed));
}

#[tokio::test]
async fn steering_during_a_summary_waits_for_it_and_answers_every_new_input() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let summarizing = fixture.attempt().await;

    assert!(summarizing.summarizing());
    fixture.send("steer-now", InputMode::Steer).await;
    let waiting = fixture.engine.session(fixture.session).await.expect("load");

    assert!(waiting.compacting);
    assert_eq!(waiting.runs.len(), 4);
    assert_eq!(waiting.pending.len(), 2);

    summarizing.reply("SUMMARY").await;
    let reply = fixture.attempt().await;

    assert_eq!(reply.request.purpose, RequestPurpose::Reply);
    assert!(reply.sends("SUMMARY"));
    assert!(reply.sends("question-5") && reply.sends("steer-now"));
    reply.reply("both answered").await;
    let finished = fixture.wait_for(|state| state.pending.is_empty()).await;
    assert_eq!(finished.runs.last().map(|run| run.inputs().len()), Some(2));
    fixture.engine.shutdown().await.expect("shutdown");
}

/// How a summary under way ends before it is written.
enum Interruption {
    Stop,
    Failure,
    Restart,
}

/// Steers while the fifth turn's summary runs, queues one more input, interrupts
/// the summary, and resumes: the steer is still answered with the fifth question,
/// and the queued input gets its own turn after.
async fn steering_survives(interruption: Interruption) {
    let database = TestDb::new();
    let mut fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let summarizing = fixture.attempt().await;
    assert!(summarizing.summarizing());
    fixture.send("steer-now", InputMode::Steer).await;
    fixture.send("queued-later", InputMode::Queue).await;

    match interruption {
        Interruption::Stop => {
            fixture
                .engine
                .stop(fixture.session)
                .await
                .expect("stop summary");
        }
        Interruption::Failure => {
            summarizing
                .output
                .send(Err(BackendError::new(
                    FailureKind::Network,
                    "Connection lost.",
                )))
                .await
                .expect("send failure");
            fixture.wait_for(|state| state.last_error.is_some()).await;
        }
        Interruption::Restart => {
            fixture
                .engine
                .shutdown()
                .await
                .expect("shutdown mid-summary");
            let session = fixture.session;
            drop(summarizing);
            fixture = Fixture::open(&database).await;
            fixture.session = session;
        }
    }
    let paused = fixture
        .engine
        .session(fixture.session)
        .await
        .expect("load interrupted session");
    assert!(paused.paused && !paused.compacting);
    assert_eq!(paused.pending.len(), 3, "every input stays queued");

    fixture
        .engine
        .resume(fixture.session)
        .await
        .expect("resume");
    let summary = fixture.attempt().await;
    assert!(summary.summarizing());
    summary.reply("SUMMARY").await;
    let reply = fixture.attempt().await;
    assert!(reply.sends("question-5") && reply.sends("steer-now"));
    assert!(
        !reply.sends("queued-later"),
        "a queued input waits its turn"
    );
    reply.reply("both answered").await;
    let later = fixture.attempt().await;
    assert!(later.sends("queued-later"));
    later.reply("answered later").await;
    let finished = fixture.wait_for(|state| state.pending.is_empty()).await;

    let batches = finished
        .runs
        .iter()
        .rev()
        .take(2)
        .map(|run| run.inputs().len())
        .collect::<Vec<_>>();
    assert_eq!(
        batches,
        [1, 2],
        "one reply for both, then one for the queued"
    );
    assert_eq!(finished.steered_through, None);
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn steering_during_a_summary_survives_stop_and_resume() {
    steering_survives(Interruption::Stop).await;
}

#[tokio::test]
async fn steering_during_a_summary_survives_its_failure() {
    steering_survives(Interruption::Failure).await;
}

#[tokio::test]
async fn steering_during_a_summary_survives_a_restart() {
    steering_survives(Interruption::Restart).await;
}

#[tokio::test]
async fn input_too_large_for_any_summary_still_pauses() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.send("short", InputMode::Queue).await;
    fixture.attempt().await.reply("short reply").await;
    fixture.wait_for(|state| state.pending.is_empty()).await;

    fixture.send(&"y".repeat(BUDGET), InputMode::Queue).await;
    let blocked = fixture.wait_for(|state| state.last_error.is_some()).await;

    assert!(blocked.paused);
    assert!(blocked.compactions.is_empty());
    assert!(
        fixture.requests.try_recv().is_err(),
        "no summary is attempted when it cannot help"
    );
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn restart_during_a_summary_pauses_without_a_partial_summary() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let summarizing = fixture.attempt().await;
    assert!(summarizing.summarizing());
    let in_flight = fixture
        .engine
        .session(fixture.session)
        .await
        .expect("capture crash fixture");
    assert!(in_flight.compacting);

    fixture
        .engine
        .shutdown()
        .await
        .expect("release first worker");
    rusqlite::Connection::open(&database.0)
        .expect("open fixture database")
        .execute(
            "UPDATE snapshots SET snapshot = ?1 WHERE session_id = ?2",
            rusqlite::params![
                serde_json::to_string(&in_flight).expect("serialize fixture"),
                in_flight.id.to_string()
            ],
        )
        .expect("restore the durable state from mid-summary");
    rusqlite::Connection::open(&database.0)
        .expect("open fixture database")
        .execute(
            "UPDATE sessions SET compacting = 1 WHERE id = ?1",
            [in_flight.id.to_string()],
        )
        .expect("mark the summary under way");
    let reopened = Fixture::open(&database).await;
    let recovered = reopened
        .engine
        .session(in_flight.id)
        .await
        .expect("load recovered session");

    assert!(recovered.paused && !recovered.compacting);
    assert!(recovered.compactions.is_empty());
    assert_eq!(recovered.pending.len(), 1);
    assert!(
        reopened.requests.try_recv().is_err(),
        "recovery starts no provider work"
    );
    reopened.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn withdrawing_the_last_input_during_a_summary_ends_it_and_survives_a_restart() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    let summarizing = fixture.attempt().await;
    assert!(summarizing.summarizing());
    let queued = fixture.wait_for(|state| state.compacting).await.pending[0].message_id;

    let withdrawn = fixture
        .engine
        .remove_queued(fixture.session, queued)
        .await
        .expect("withdraw the input being summarized for");

    assert!(withdrawn.pending.is_empty());
    assert!(!withdrawn.compacting && !withdrawn.paused);
    // Canceled output is dropped, whether or not the aborted stream still listens.
    let _ = summarizing
        .output
        .send(Ok(StreamEvent::TextDelta("UNNEEDED SUMMARY".to_owned())))
        .await;
    let reloaded = fixture.engine.session(fixture.session).await.expect("load");
    assert!(!reloaded.compacting && reloaded.compactions.is_empty());
    fixture.engine.shutdown().await.expect("shutdown");
    drop(fixture);

    // Earlier builds saved this state: nothing queued and the summary still marked.
    let stuck = SessionSnapshot {
        compacting: true,
        ..withdrawn
    };
    rusqlite::Connection::open(&database.0)
        .expect("open fixture database")
        .execute(
            "UPDATE snapshots SET snapshot = ?1 WHERE session_id = ?2",
            rusqlite::params![
                serde_json::to_string(&stuck).expect("serialize fixture"),
                stuck.id.to_string()
            ],
        )
        .expect("write the stuck state");
    rusqlite::Connection::open(&database.0)
        .expect("open fixture database")
        .execute(
            "UPDATE sessions SET compacting = 1 WHERE id = ?1",
            [stuck.id.to_string()],
        )
        .expect("mark the summary under way");
    let reopened = Fixture::open(&database).await;
    let recovered = reopened
        .engine
        .session(stuck.id)
        .await
        .expect("load recovered session");

    assert!(!recovered.compacting && !recovered.paused);
    reopened.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn the_model_window_sets_the_budget_when_the_engine_has_no_cap() {
    let database = TestDb::new();
    // 90% of 3,000 tokens at three bytes each is 8,100 bytes, just under the capped budget.
    let fixture = Fixture::open_with(&database, Limit::ModelWindow(3_000)).await;
    fixture.fill().await;

    let summarizing = fixture.attempt().await;

    assert!(summarizing.summarizing());
    let usage = fixture
        .engine
        .session(fixture.session)
        .await
        .expect("load")
        .context_usage(Some(3_000), DEFAULT_COMPACT_AT_PERCENT, "");
    assert_eq!(usage.window_tokens, 3_000);
    assert_eq!(usage.compact_at_tokens, 2_700);
    assert!(
        usage.estimated_tokens > usage.compact_at_tokens,
        "{usage:?}"
    );
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_lower_threshold_summarizes_sooner_from_the_next_request() {
    let database = TestDb::new();
    // 90% of 5,000 tokens is 13,500 bytes, room for six turns; 50% is 7,500 bytes.
    let fixture = Fixture::open_with(&database, Limit::ModelWindow(5_000)).await;
    fixture.fill().await;
    let fifth = fixture.attempt().await;
    assert!(
        !fifth.summarizing(),
        "five turns fit at the default threshold"
    );
    fifth.reply(&turn_text("answer", 5)).await;
    fixture.wait_for(|state| state.pending.is_empty()).await;

    fixture
        .engine
        .configure(EngineSettings {
            compact_at_percent: 50,
            ..EngineSettings::default()
        })
        .await
        .expect("change threshold");
    fixture
        .send(&turn_text("question", 6), InputMode::Queue)
        .await;

    assert!(fixture.attempt().await.summarizing());
    let usage = fixture
        .engine
        .session(fixture.session)
        .await
        .expect("load")
        .context_usage(Some(5_000), 50, "");
    assert_eq!(usage.compact_at_tokens, 2_500);
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_second_summary_folds_in_the_first_and_replaces_it() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture.fill().await;
    fixture
        .attempt()
        .await
        .reply("FIRST-SUMMARY of turns one to three")
        .await;
    fixture.attempt().await.reply(&turn_text("answer", 5)).await;
    fixture.wait_for(|state| state.pending.is_empty()).await;

    let mut turn = 6;
    let second = loop {
        assert!(turn < 20, "the context fills again within a few turns");
        fixture
            .send(&turn_text("question", turn), InputMode::Queue)
            .await;
        let attempt = fixture.attempt().await;

        if attempt.summarizing() {
            break attempt;
        }

        attempt.reply(&turn_text("answer", turn)).await;
        fixture.wait_for(|state| state.pending.is_empty()).await;
        turn += 1;
    };

    assert!(
        second.sends("FIRST-SUMMARY"),
        "the earlier summary is folded in"
    );
    assert!(
        !second.sends("question-1 "),
        "what it already covers is not resent"
    );
    second.reply("SECOND-SUMMARY of everything older").await;
    let reply = fixture.attempt().await;
    assert!(!reply.summarizing());
    assert!(reply.sends("SECOND-SUMMARY"));
    assert!(
        !reply.sends("FIRST-SUMMARY"),
        "only the latest summary is sent"
    );
    assert!(reply.sends(&format!("question-{turn}")));
    reply.reply(&turn_text("answer", turn)).await;
    let finished = fixture.wait_for(|state| state.pending.is_empty()).await;

    assert_eq!(finished.compactions.len(), 2);
    let through = |compaction: usize| {
        finished
            .runs
            .iter()
            .position(|run| run.id == finished.compactions[compaction].through_run)
            .expect("the summary's run is kept")
    };
    assert!(through(1) > through(0), "the second covers later runs");
    assert!(
        finished.compactions[1]
            .message_ids
            .iter()
            .all(|id| !finished.compactions[0].message_ids.contains(id)),
        "each summary lists only the messages it newly folded in"
    );
    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn summaries_keep_the_default_effort_chosen_for_replies() {
    let database = TestDb::new();
    let fixture = Fixture::open(&database).await;
    fixture
        .engine
        .configure(EngineSettings {
            reasoning_efforts: vec![ModelEffort {
                model: model(),
                effort: ReasoningEffort::High,
            }],
            ..EngineSettings::default()
        })
        .await
        .expect("choose an effort");
    fixture.fill().await;

    let summarizing = fixture.attempt().await;
    summarizing.reply("SUMMARY-MARKER").await;
    let reply = fixture.attempt().await;

    assert!(summarizing.summarizing());
    assert_eq!(summarizing.request.effort, None);
    assert!(!reply.summarizing());
    assert_eq!(reply.request.effort, Some(ReasoningEffort::High));
    fixture.engine.shutdown().await.expect("shutdown");
}
