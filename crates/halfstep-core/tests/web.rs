//! Provider-run web steps and citations as a reply streams and after it is saved.

pub mod support;

use halfstep_core::{
    ChatEngine, EngineSettings, InputMode, ModelSelection, Provider, RequestPurpose, RunStatus,
    StreamEvent, WebAccess, WebActivity, WebSource,
};
use support::{Attempt, TestDb, backend, next_attempt, wait_for};
use tokio::runtime::Handle;

fn model() -> ModelSelection {
    ModelSelection {
        provider: Provider::Anthropic,
        model: "fixture-model".to_owned(),
        account_id: None,
        display_name: None,
    }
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
    let (backend, attempts) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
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
    let first = next_attempt(&attempts).await;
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
    let attempt = next_attempt(&attempts).await;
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
