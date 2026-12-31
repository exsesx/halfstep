//! Model-written conversation titles, with a synthetic backend.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatError, ChatRequest, ChatStream,
    CredentialId, EngineEvent, EngineSettings, FailureKind, InputMode, ModelEffort, ModelSelection,
    Provider, ReasoningEffort, RequestPurpose, Role, RunStatus, SessionSnapshot, StreamEvent,
    next_message_request,
};
use tokio::runtime::Handle;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);

        Self(std::env::temp_dir().join(format!(
            "halfstep-titles-{}-{sequence}.sqlite",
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
    /// Whether the connection has a title model, as every real one does.
    titles: bool,
    title_lookups: AtomicU64,
    credential_id: Mutex<CredentialId>,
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

    fn title_model(&self, chat: &ModelSelection) -> Option<ModelSelection> {
        self.title_lookups.fetch_add(1, Ordering::Relaxed);

        self.titles.then(|| ModelSelection {
            model: "fixture-fast".to_owned(),
            ..chat.clone()
        })
    }

    fn credential_id(&self, _provider: Provider) -> Option<CredentialId> {
        Some(*self.credential_id.lock().expect("credential id lock"))
    }
}

struct Fixture {
    _database: TestDb,
    engine: ChatEngine,
    backend: Arc<TestBackend>,
    requests: Receiver<Attempt>,
    events: Receiver<EngineEvent>,
}

async fn open(titles: bool) -> Fixture {
    let database = TestDb::new();
    let (requests, receiver) = async_channel::bounded(8);
    let backend = Arc::new(TestBackend {
        requests,
        titles,
        title_lookups: AtomicU64::new(0),
        credential_id: Mutex::default(),
    });
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .expect("open test storage");
    let events = engine.subscribe().await.expect("subscribe");

    Fixture {
        _database: database,
        engine,
        backend,
        requests: receiver,
        events,
    }
}

fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::Anthropic,
        model: "fixture-model".to_owned(),
        account_id: Some("account".to_owned()),
        display_name: None,
    }
}

async fn next_attempt(requests: &Receiver<Attempt>) -> Attempt {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("provider attempt should be scheduled")
        .expect("test backend remains open")
}

impl Fixture {
    /// A session read after completion waits for the worker's synchronous title
    /// selection, even if a spawned request hasn't reached the backend yet.
    async fn assert_title_lookups(
        &self,
        session: &SessionSnapshot,
        expected: u64,
    ) -> SessionSnapshot {
        let current = self.engine.session(session.id).await.expect("load");

        assert!(!current.is_running());
        assert_eq!(self.backend.title_lookups.load(Ordering::Relaxed), expected);
        assert!(self.requests.is_empty(), "no further request expected");

        current
    }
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

/// Sends `text` and finishes its reply, returning the reply's request.
async fn exchange(fixture: &Fixture, session: &SessionSnapshot, text: &str) -> ChatRequest {
    fixture
        .engine
        .submit(session.id, text.to_owned(), InputMode::Queue, model())
        .await
        .expect("accept input");
    let reply = next_attempt(&fixture.requests).await;
    assert_eq!(reply.request.purpose, RequestPurpose::Reply);
    complete(&reply, "A synthetic answer.").await;
    wait_for(&fixture.events, |snapshot| {
        snapshot
            .runs
            .last()
            .is_some_and(|run| run.id == reply.request.run_id && run.status == RunStatus::Complete)
    })
    .await;

    reply.request
}

#[tokio::test]
async fn the_first_reply_is_followed_by_one_title_from_the_title_model() {
    let fixture = open(true).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");

    exchange(
        &fixture,
        &session,
        "```json\n{\"broken\": }\n```\nWhy won't this parse?",
    )
    .await;
    let titling = next_attempt(&fixture.requests).await;
    let answered = fixture.engine.session(session.id).await.expect("load");

    assert_eq!(
        answered.title, "```json",
        "the first line stays until a title arrives"
    );
    assert_eq!(titling.request.purpose, RequestPurpose::Title);
    assert_eq!(titling.request.selection.model, "fixture-fast");
    assert_eq!(
        titling.request.selection.account_id.as_deref(),
        Some("account")
    );
    assert_eq!(titling.request.messages[0].role, Role::System);
    assert!(
        titling.request.messages[1]
            .content
            .contains("Why won't this parse?")
    );

    complete(&titling, "\"JSON parse error.\"").await;
    let titled = wait_for(&fixture.events, |snapshot| snapshot.title != "```json").await;

    assert_eq!(titled.title, "JSON parse error");
    assert_eq!(
        titled.updated_at_ms, answered.updated_at_ms,
        "a title does not move the conversation in the list"
    );
    let listed = fixture.engine.list_sessions().await.expect("list");
    assert_eq!(listed[0].title, "JSON parse error");

    let export = fixture
        .engine
        .export_session(session.id)
        .await
        .expect("export");
    let export: serde_json::Value = serde_json::from_str(&export).expect("export JSON");
    let accepted = &export["journal"][1];
    assert_eq!(accepted["kind"], "accepted");
    assert!(accepted.get("title").is_none());
    assert!(accepted.get("superseded").is_none());
    assert_eq!(accepted["message"]["content"], answered.messages[0].content);

    exchange(&fixture, &session, "And with a trailing comma?").await;
    let answered = fixture.assert_title_lookups(&session, 1).await;
    assert_eq!(answered.messages.len(), 4);
    assert!(answered.pending.is_empty());

    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn the_title_leaves_out_inputs_still_waiting_in_the_queue() {
    let fixture = open(true).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");
    fixture
        .engine
        .submit(
            session.id,
            "Plan a weekend in Lisbon".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("accept input");
    let reply = next_attempt(&fixture.requests).await;
    fixture
        .engine
        .submit(
            session.id,
            "QUEUED-QUESTION".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("queue input");

    complete(&reply, "A synthetic answer.").await;
    let attempts = [
        next_attempt(&fixture.requests).await,
        next_attempt(&fixture.requests).await,
    ];
    let titling = attempts
        .iter()
        .find(|attempt| attempt.request.purpose == RequestPurpose::Title)
        .expect("the first reply asks for a title");
    let transcript = &titling.request.messages[1].content;

    assert!(
        transcript.contains("Plan a weekend in Lisbon"),
        "{transcript}"
    );
    assert!(!transcript.contains("QUEUED-QUESTION"), "{transcript}");

    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn regenerating_replaces_the_title_and_a_failure_keeps_it() {
    let fixture = open(true).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");
    exchange(&fixture, &session, "Plan a weekend in Lisbon").await;
    let automatic = next_attempt(&fixture.requests).await;
    let mut joined = std::pin::pin!(fixture.engine.regenerate_title(session.id));
    assert!(futures_util::poll!(joined.as_mut()).is_pending());

    automatic
        .output
        .send(Err(BackendError::new(FailureKind::Network, "offline")))
        .await
        .expect("title stream accepts a failure");
    let result = tokio::time::timeout(Duration::from_secs(5), joined)
        .await
        .expect("the automatic title request finished");
    assert!(matches!(result, Err(ChatError::TitleFailed(_))));
    let failed = fixture.assert_title_lookups(&session, 1).await;
    assert_eq!(
        failed.title, "Plan a weekend in Lisbon",
        "a failed automatic title keeps the first line quietly"
    );

    let first = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.regenerate_title(session.id).await }
    });
    let titling = next_attempt(&fixture.requests).await;
    // One poll queues the second request; the answer below reaches the worker after it.
    let mut second = std::pin::pin!(fixture.engine.regenerate_title(session.id));
    assert!(futures_util::poll!(second.as_mut()).is_pending());
    complete(&titling, "Weekend in Lisbon").await;

    let first = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first answered")
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second answered");
    for snapshot in [first, second] {
        assert_eq!(snapshot.expect("regenerated").title, "Weekend in Lisbon");
    }
    fixture.assert_title_lookups(&session, 2).await;

    let failing = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.regenerate_title(session.id).await }
    });
    let titling = next_attempt(&fixture.requests).await;
    complete(&titling, "  ").await;
    let error = failing
        .await
        .unwrap()
        .expect_err("an empty answer is no title");

    assert!(matches!(error, ChatError::TitleFailed(_)), "{error:?}");
    assert_eq!(
        fixture.engine.session(session.id).await.unwrap().title,
        "Weekend in Lisbon"
    );

    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn connections_without_a_title_model_keep_first_line_titles() {
    let fixture = open(false).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");
    exchange(&fixture, &session, "Explain borrow checking").await;
    fixture.assert_title_lookups(&session, 1).await;

    let error = fixture
        .engine
        .regenerate_title(session.id)
        .await
        .expect_err("nothing can write the title");

    assert!(matches!(error, ChatError::TitleFailed(_)), "{error:?}");
    assert_eq!(
        fixture.engine.session(session.id).await.unwrap().title,
        "Explain borrow checking"
    );

    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn deleting_a_conversation_answers_a_waiting_regeneration() {
    let fixture = open(true).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");
    fixture
        .engine
        .submit(
            session.id,
            "Draft a toast".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("accept input");
    let _reply = next_attempt(&fixture.requests).await;

    let waiting = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.regenerate_title(session.id).await }
    });
    let _titling = next_attempt(&fixture.requests).await;
    fixture
        .engine
        .delete_session(session.id)
        .await
        .expect("delete");

    let error = waiting
        .await
        .unwrap()
        .expect_err("the conversation is gone");
    assert!(
        matches!(error, ChatError::NotFound(id) if id == session.id),
        "{error:?}"
    );

    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_rename_sticks_until_the_user_regenerates() {
    let fixture = open(true).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");

    let empty = fixture
        .engine
        .rename_session(session.id, " \n ".to_owned())
        .await
        .expect_err("a blank name is rejected");
    assert!(matches!(empty, ChatError::EmptyTitle), "{empty:?}");

    let renamed = fixture
        .engine
        .rename_session(session.id, "  Trip\nplanning  ".to_owned())
        .await
        .expect("rename");
    assert_eq!(renamed.title, "Trip planning");
    assert!(renamed.title_edited);

    exchange(&fixture, &session, "Plan a weekend in Lisbon").await;
    let answered = fixture.assert_title_lookups(&session, 0).await;
    assert_eq!(answered.title, "Trip planning");

    let waiting = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.regenerate_title(session.id).await }
    });
    let titling = next_attempt(&fixture.requests).await;
    fixture
        .engine
        .rename_session(session.id, "Lisbon".to_owned())
        .await
        .expect("rename during regeneration");
    let _ = titling
        .output
        .send(Ok(StreamEvent::TextDelta("Too late".to_owned())))
        .await;
    assert_eq!(waiting.await.unwrap().expect("answered").title, "Lisbon");

    let regenerated = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.regenerate_title(session.id).await }
    });
    complete(&next_attempt(&fixture.requests).await, "Weekend in Lisbon").await;
    let regenerated = regenerated.await.unwrap().expect("regenerated");

    assert_eq!(regenerated.title, "Weekend in Lisbon");
    assert!(!regenerated.title_edited);

    let export = fixture
        .engine
        .export_session(session.id)
        .await
        .expect("export");
    let export: serde_json::Value = serde_json::from_str(&export).expect("export JSON");
    let titles: Vec<_> = export["journal"]
        .as_array()
        .expect("journal")
        .iter()
        .filter(|event| event["kind"] == "title_set")
        .collect();
    assert_eq!(titles.len(), 3);
    for event in &titles[..2] {
        assert_eq!(event["title"], "");
        assert_eq!(event["edited"], true);
        assert_eq!(event["superseded"], true);
    }
    assert_eq!(titles[2]["title"], regenerated.title);
    assert_eq!(titles[2]["edited"], false);
    assert!(titles[2].get("superseded").is_none());
    assert_eq!(
        fixture.engine.list_sessions().await.unwrap()[0].title,
        "Weekend in Lisbon"
    );

    fixture.engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn titles_keep_the_default_effort_chosen_for_replies() {
    let fixture = open(true).await;
    let session = fixture
        .engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create session");
    let title_model = ModelSelection {
        model: "fixture-fast".to_owned(),
        ..model()
    };
    let efforts = [model(), title_model]
        .map(|model| ModelEffort {
            model,
            effort: ReasoningEffort::Max,
        })
        .to_vec();
    fixture
        .engine
        .configure(EngineSettings {
            reasoning_efforts: efforts,
            ..EngineSettings::default()
        })
        .await
        .expect("choose an effort");

    let reply = exchange(&fixture, &session, "Name this conversation").await;
    let titling = next_attempt(&fixture.requests).await;

    assert_eq!(reply.effort, Some(ReasoningEffort::Max));
    assert_eq!(titling.request.purpose, RequestPurpose::Title);
    assert_eq!(titling.request.effort, None);
}

#[tokio::test]
async fn reply_and_automatic_title_keep_their_credential_revision() {
    let fixture = open(true).await;
    let engine = &fixture.engine;
    let first = fixture.backend.credential_id(model().provider).unwrap();
    let session = engine
        .create_session("New conversation".to_owned())
        .await
        .expect("create");

    engine
        .submit(
            session.id,
            "Plan a weekend in Lisbon".to_owned(),
            InputMode::Queue,
            model(),
        )
        .await
        .expect("accept input");
    let reply = next_attempt(&fixture.requests).await;
    assert_eq!(reply.request.credential_id, Some(first));

    let second = CredentialId::new();
    *fixture.backend.credential_id.lock().unwrap() = second;
    complete(&reply, "A synthetic answer.").await;

    let automatic = next_attempt(&fixture.requests).await;
    assert_eq!(automatic.request.purpose, RequestPurpose::Title);
    assert_eq!(automatic.request.credential_id, Some(first));
    complete(&automatic, "Lisbon").await;

    let titled = wait_for(&fixture.events, |snapshot| snapshot.title == "Lisbon").await;
    let suggestion = next_message_request(&titled, "").expect("a finished reply");
    assert_eq!(suggestion.credential_id, Some(first));

    let exported = engine.export_session(session.id).await.expect("export");
    assert!(!exported.contains("credential_id"), "{exported}");

    let regenerating = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.regenerate_title(session.id).await }
    });
    let explicit = next_attempt(&fixture.requests).await;
    assert_eq!(explicit.request.credential_id, Some(second));
    complete(&explicit, "Lisbon again").await;

    let regenerated = tokio::time::timeout(Duration::from_secs(5), regenerating)
        .await
        .expect("title regeneration timed out")
        .expect("regeneration task")
        .expect("regenerate title");
    assert_eq!(regenerated.title, "Lisbon again");

    fixture.engine.shutdown().await.expect("shutdown");
}
