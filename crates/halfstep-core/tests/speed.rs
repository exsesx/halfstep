//! Fast replies and thinking efforts for the models the user chose them for.

pub mod support;

use async_channel::Receiver;
use halfstep_core::{
    ChatEngine, ChatRequest, EngineEvent, EngineSettings, InputMode, ModelEffort, ModelSelection,
    Provider, ReasoningEffort, RunStatus, SessionSnapshot, Speed, StreamEvent,
    next_message_request,
};
use support::{Attempt, TestDb, backend, next_attempt, wait_for};
use tokio::runtime::Handle;

fn model(id: &str, account: Option<&str>) -> ModelSelection {
    ModelSelection {
        provider: Provider::ChatGpt,
        model: id.to_owned(),
        account_id: account.map(str::to_owned),
        display_name: None,
    }
}

/// Sends one input as `selection`, finishes its reply, and returns the speed it ran at.
async fn reply_speed(
    engine: &ChatEngine,
    session: &SessionSnapshot,
    attempts: &Receiver<Attempt>,
    events: &Receiver<EngineEvent>,
    selection: ModelSelection,
) -> Speed {
    reply(engine, session, attempts, events, selection)
        .await
        .0
        .speed
}

/// Sends one input as `selection`, finishes its reply, and returns the reply's
/// request with the conversation as it then stands.
async fn reply(
    engine: &ChatEngine,
    session: &SessionSnapshot,
    attempts: &Receiver<Attempt>,
    events: &Receiver<EngineEvent>,
    selection: ModelSelection,
) -> (ChatRequest, SessionSnapshot) {
    engine
        .submit(session.id, "Hello".to_owned(), InputMode::Queue, selection)
        .await
        .expect("accept input");
    let attempt = next_attempt(attempts).await;
    let runs = wait_for(events, |snapshot| !snapshot.runs.is_empty())
        .await
        .runs
        .len();

    for event in [
        StreamEvent::TextDelta("Hi.".into()),
        StreamEvent::Completed {
            finish_reason: None,
        },
    ] {
        attempt.output.send(Ok(event)).await.expect("stream open");
    }
    let finished = wait_for(events, |snapshot| {
        snapshot.runs.len() == runs
            && snapshot.runs.last().map(|run| run.status) == Some(RunStatus::Complete)
    })
    .await;

    (attempt.request, finished)
}

#[tokio::test]
async fn replies_run_fast_only_for_the_models_and_account_turned_on() {
    let database = TestDb::new();
    let (backend, attempts) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open test storage");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Speed fixture".to_owned())
        .await
        .expect("create session");
    let fast = model("gpt-6.1-sol", Some("account-a"));

    let before = reply_speed(&engine, &session, &attempts, &events, fast.clone()).await;

    engine
        .configure(EngineSettings {
            fast_models: vec![fast.clone()],
            ..EngineSettings::default()
        })
        .await
        .expect("turn fast mode on");
    let on = reply_speed(&engine, &session, &attempts, &events, fast.clone()).await;
    let other_model = reply_speed(
        &engine,
        &session,
        &attempts,
        &events,
        model("gpt-6-luna", Some("account-a")),
    )
    .await;
    let other_account = reply_speed(
        &engine,
        &session,
        &attempts,
        &events,
        model("gpt-6.1-sol", Some("account-b")),
    )
    .await;

    engine
        .configure(EngineSettings::default())
        .await
        .expect("turn fast mode off");
    let off = reply_speed(&engine, &session, &attempts, &events, fast).await;

    assert_eq!(before, Speed::Standard);
    assert_eq!(on, Speed::Fast);
    assert_eq!(other_model, Speed::Standard);
    assert_eq!(other_account, Speed::Standard);
    assert_eq!(off, Speed::Standard);
}

#[tokio::test]
async fn replies_carry_the_effort_chosen_for_their_model_and_account() {
    let database = TestDb::new();
    let (backend, attempts) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .expect("open test storage");
    let events = engine.subscribe().await.expect("subscribe");
    let session = engine
        .create_session("Effort fixture".to_owned())
        .await
        .expect("create session");
    let chosen = model("gpt-6.1-sol", Some("account-a"));

    let (before, _) = reply(&engine, &session, &attempts, &events, chosen.clone()).await;

    engine
        .configure(EngineSettings {
            reasoning_efforts: vec![ModelEffort {
                model: chosen.clone(),
                effort: ReasoningEffort::XHigh,
            }],
            ..EngineSettings::default()
        })
        .await
        .expect("choose an effort");
    let (on, finished) = reply(&engine, &session, &attempts, &events, chosen.clone()).await;
    let (other_model, _) = reply(
        &engine,
        &session,
        &attempts,
        &events,
        model("gpt-6-luna", Some("account-a")),
    )
    .await;
    let (other_account, _) = reply(
        &engine,
        &session,
        &attempts,
        &events,
        model("gpt-6.1-sol", Some("account-b")),
    )
    .await;
    let suggestion = next_message_request(&finished, "").expect("a finished reply");

    engine
        .configure(EngineSettings::default())
        .await
        .expect("clear the effort");
    let (cleared, _) = reply(&engine, &session, &attempts, &events, chosen).await;

    assert_eq!(before.effort, None);
    assert_eq!(on.effort, Some(ReasoningEffort::XHigh));
    assert_eq!(other_model.effort, None);
    assert_eq!(other_account.effort, None);
    assert_eq!(suggestion.selection.model, "gpt-6.1-sol");
    assert_eq!(suggestion.effort, None);
    assert_eq!(cleared.effort, None);
}

#[test]
fn efforts_are_saved_by_their_wire_names() {
    let saved = serde_json::to_value(ReasoningEffort::XHigh).expect("serialize");
    let names: Vec<_> = ReasoningEffort::ALL
        .iter()
        .map(|effort| serde_json::to_value(effort).expect("serialize"))
        .collect();

    assert_eq!(saved, "xhigh");
    assert_eq!(
        serde_json::from_value::<ReasoningEffort>(saved).expect("deserialize"),
        ReasoningEffort::XHigh
    );
    assert_eq!(
        names,
        ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(ReasoningEffort::XHigh.label(), "Extra high");
}
