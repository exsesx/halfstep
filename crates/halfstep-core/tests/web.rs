//! Provider-run web steps and citations as a reply streams and after it is saved.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatRequest, ChatStream, EngineEvent,
    EngineSettings, FailureKind, InputMode, ModelSelection, Provider, RequestPurpose, RunStatus,
    SessionSnapshot, StreamEvent, WebAccess, WebActivity, WebSource,
};
use tokio::runtime::Handle;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);

        Self(std::env::temp_dir().join(format!(
            "halfstep-core-web-{}-{sequence}.sqlite",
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

struct Attempt {
    request: ChatRequest,
    output: Sender<Result<StreamEvent, BackendError>>,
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

fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::Anthropic,
        model: "fixture-model".to_owned(),
        account_id: None,
        display_name: None,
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

async fn send(attempt: &Attempt, event: StreamEvent) {
    attempt
        .output
        .send(Ok(event))
        .await
        .expect("active stream accepts events");
}

#[tokio::test]
async fn web_steps_show_while_running_and_cited_pages_are_saved_with_the_run() {
    let database = TestDb::new();
    let (requests, attempts) = async_channel::bounded(8);
    let engine = ChatEngine::open(
        &database.0,
        Arc::new(TestBackend { requests }),
        &Handle::current(),
    )
    .await
    .expect("open test storage");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Web fixture".to_owned())
        .await
        .expect("create session");

    engine
        .submit(session.id, "First".to_owned(), InputMode::Queue, model())
        .await
        .expect("accept without web");
    let first = attempts.recv().await.expect("first attempt");
    assert_eq!(first.request.web, WebAccess::Off);
    send(&first, StreamEvent::TextDelta("Plain.".into())).await;
    send(
        &first,
        StreamEvent::Completed {
            finish_reason: None,
        },
    )
    .await;
    wait_for(&events, |session| {
        session.runs.last().map(|run| run.status) == Some(RunStatus::Complete)
    })
    .await;

    engine
        .configure(EngineSettings {
            web: WebAccess::Search,
            ..EngineSettings::default()
        })
        .await
        .expect("allow web");
    engine
        .submit(session.id, "Second".to_owned(), InputMode::Queue, model())
        .await
        .expect("accept with web");
    let attempt = attempts.recv().await.expect("second attempt");
    assert_eq!(attempt.request.web, WebAccess::Search);
    assert_eq!(attempt.request.purpose, RequestPurpose::Reply);

    let searching = WebActivity::Searching {
        query: Some("rust 1.90".into()),
    };
    send(&attempt, StreamEvent::Web(searching.clone())).await;
    let running = wait_for(&events, |session| {
        session
            .runs
            .last()
            .is_some_and(|run| run.web_activity.is_some())
    })
    .await;
    assert_eq!(running.runs.last().unwrap().web_activity, Some(searching));

    let source = WebSource {
        url: "https://blog.rust-lang.org/".into(),
        title: Some("Rust Blog".into()),
    };
    send(&attempt, StreamEvent::TextDelta("It shipped.".into())).await;
    let writing = wait_for(&events, |session| {
        session.messages.last().unwrap().content == "It shipped."
    })
    .await;
    assert_eq!(writing.runs.last().unwrap().web_activity, None);

    send(&attempt, StreamEvent::Cited(source.clone())).await;
    send(&attempt, StreamEvent::Cited(source.clone())).await;
    send(
        &attempt,
        StreamEvent::Completed {
            finish_reason: None,
        },
    )
    .await;
    let done = wait_for(&events, |session| {
        session.runs.last().map(|run| run.status) == Some(RunStatus::Complete)
    })
    .await;
    assert_eq!(
        done.runs.last().unwrap().sources,
        std::slice::from_ref(&source)
    );

    let reloaded = engine.session(session.id).await.expect("reload");
    assert_eq!(reloaded.runs.last().unwrap().sources, [source]);
    assert!(reloaded.runs[0].sources.is_empty());
    assert_eq!(reloaded.runs.last().unwrap().web_activity, None);
}
