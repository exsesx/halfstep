use std::{path::PathBuf, sync::Arc, time::Duration};

mod support;

use async_channel::{Receiver, Sender};
use base64::Engine as _;
use halfstep_core::{
    Backend, BackendError, BackendFuture, ChatEngine, ChatError, ChatRequest, ChatStream,
    EngineEvent, ImageInput, InputMode, MAX_CONTEXT_IMAGE_BYTES, MAX_IMAGE_BYTES,
    MAX_IMAGE_DIMENSION, MAX_IMAGES_PER_MESSAGE, ModelSelection, PDF_MIME_TYPE, Provider,
    SessionSnapshot, StreamEvent,
};
use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
use rusqlite::Connection;
use tokio::runtime::Handle;

struct TestDb(PathBuf);

impl TestDb {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("halfstep-images-{}.sqlite", uuid::Uuid::new_v4())))
    }

    fn connect(&self) -> Connection {
        Connection::open(&self.0).expect("open temporary fixture")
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
    request: ChatRequest,
    output: Sender<Result<StreamEvent, BackendError>>,
}

impl Backend for TestBackend {
    fn stream(&self, request: ChatRequest) -> BackendFuture<'_> {
        Box::pin(async move {
            let (output, receiver) = async_channel::bounded(8);
            self.0
                .send(Attempt { request, output })
                .await
                .expect("test controller exists");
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

fn selection() -> ModelSelection {
    ModelSelection {
        provider: Provider::OpenAi,
        model: "image-fixture".into(),
        account_id: None,
        display_name: None,
    }
}

fn png(width: u32, height: u32, color: u8) -> ImageInput {
    let mut data = Vec::new();
    PngEncoder::new(&mut data)
        .write_image(
            &vec![color; (width * height * 3) as usize],
            width,
            height,
            ColorType::Rgb8.into(),
        )
        .expect("encode synthetic fixture image");

    ImageInput {
        mime_type: "image/png".into(),
        data,
        name: None,
        pages: None,
    }
}

async fn attempt(requests: &Receiver<Attempt>) -> Attempt {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("provider request arrives")
        .expect("test backend remains open")
}

async fn changed(
    events: &Receiver<EngineEvent>,
    matches: impl Fn(&SessionSnapshot) -> bool,
) -> SessionSnapshot {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(snapshot) = support::follow(events.recv().await.expect("engine open"))
                && matches(&snapshot)
            {
                return snapshot;
            }
        }
    })
    .await
    .expect("expected state arrives")
}

async fn complete(attempt: &Attempt) {
    attempt
        .output
        .send(Ok(StreamEvent::Completed {
            finish_reason: None,
        }))
        .await
        .expect("complete fixture");
}

#[tokio::test]
async fn images_are_durable_isolated_and_replayed_without_entering_snapshot_payloads() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .unwrap();
    let events = engine.subscribe().await.unwrap();
    let session = engine
        .create_session("New conversation".into())
        .await
        .unwrap();
    let first_image = png(2, 3, 31);
    let queued_image = png(3, 2, 79);

    engine
        .submit_with_images(
            session.id,
            String::new(),
            InputMode::Queue,
            selection(),
            vec![first_image.clone()],
        )
        .await
        .unwrap();
    let first = attempt(&requests).await;
    assert!(first.request.messages[0].content.is_empty());
    assert_eq!(
        first.request.messages[0].images.as_slice(),
        std::slice::from_ref(&first_image)
    );
    let count: i64 = database
        .connect()
        .query_row("SELECT COUNT(*) FROM images", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1, "image commits before provider execution");

    first
        .output
        .send(Ok(StreamEvent::TextDelta("Retained partial".into())))
        .await
        .unwrap();
    changed(&events, |state| {
        state
            .messages
            .iter()
            .any(|message| message.content == "Retained partial")
    })
    .await;
    engine
        .submit_with_images(
            session.id,
            "Queued image question".into(),
            InputMode::Queue,
            selection(),
            vec![queued_image.clone()],
        )
        .await
        .unwrap();
    let (crash_snapshot, crash_sequence): (String, i64) = database
        .connect()
        .query_row(
            "SELECT snapshot, projected_sequence FROM snapshots JOIN sessions
             ON sessions.id = snapshots.session_id WHERE id = ?1",
            [session.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let stopped = engine.stop(session.id).await.unwrap();
    let first_id = stopped.messages[0].images[0].id;
    assert_eq!(stopped.title, "Image conversation");
    assert_eq!(stopped.messages[0].images[0].width, 2);
    assert_eq!(stopped.messages[0].images[0].height, 3);
    assert_eq!(stopped.runs[0].context.image_count, 1);
    assert_eq!(stopped.runs[0].context.image_bytes, first_image.data.len());
    assert_eq!(
        stopped.runs[0].context.image_budget_bytes,
        MAX_CONTEXT_IMAGE_BYTES
    );
    engine.shutdown().await.unwrap();

    let connection = database.connect();
    let crashed: SessionSnapshot = serde_json::from_str(&crash_snapshot).unwrap();
    connection.execute(
        "UPDATE sessions SET projected_sequence = ?2, paused = ?3, updated_at_ms = ?4 WHERE id = ?1",
        rusqlite::params![session.id.to_string(), crash_sequence, crashed.paused, i64::try_from(crashed.updated_at_ms).unwrap()],
    ).unwrap();
    connection
        .execute(
            "UPDATE snapshots SET snapshot = ?2 WHERE session_id = ?1",
            rusqlite::params![session.id.to_string(), crash_snapshot],
        )
        .unwrap();
    connection
        .execute("DELETE FROM events WHERE sequence > ?1", [crash_sequence])
        .unwrap();
    let snapshot: String = connection
        .query_row(
            "SELECT snapshot FROM snapshots WHERE session_id = ?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !snapshot.contains("\"data\""),
        "snapshots contain metadata, not payloads"
    );
    let payloads: Vec<String> = connection
        .prepare("SELECT payload FROM events")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(payloads.iter().all(|payload| !payload.contains("\"data\"")));
    assert!(requests.try_recv().is_err());

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let events = reopened.subscribe().await.unwrap();
    let recovered = reopened.session(session.id).await.unwrap();
    assert!(recovered.paused);
    assert_eq!(
        recovered.runs[0].status,
        halfstep_core::RunStatus::Interrupted
    );
    assert_eq!(recovered.pending.len(), 2);
    assert_eq!(
        reopened.image(session.id, first_id).await.unwrap(),
        first_image
    );
    assert!(
        requests.try_recv().is_err(),
        "opening history never submits images"
    );
    reopened.resume(session.id).await.unwrap();
    let resumed = attempt(&requests).await;
    let images: Vec<_> = resumed
        .request
        .messages
        .iter()
        .flat_map(|message| &message.images)
        .collect();
    assert_eq!(
        images,
        [&first_image],
        "a future queued image must not leak into Resume"
    );
    assert!(
        resumed
            .request
            .messages
            .iter()
            .any(|message| message.content == "Retained partial")
    );
    complete(&resumed).await;
    let queued = attempt(&requests).await;
    let images: Vec<_> = queued
        .request
        .messages
        .iter()
        .flat_map(|message| &message.images)
        .collect();
    assert_eq!(images, [&first_image, &queued_image]);
    complete(&queued).await;
    changed(&events, |state| state.pending.is_empty()).await;

    let isolated = reopened.create_session("Separate".into()).await.unwrap();
    assert!(matches!(
        reopened.image(isolated.id, first_id).await,
        Err(ChatError::ImageNotFound(_))
    ));
    reopened
        .submit(
            isolated.id,
            "Unrelated".into(),
            InputMode::Queue,
            selection(),
        )
        .await
        .unwrap();
    let separate = attempt(&requests).await;
    assert!(
        separate
            .request
            .messages
            .iter()
            .all(|message| message.images.is_empty())
    );
    complete(&separate).await;

    let export: serde_json::Value =
        serde_json::from_str(&reopened.export_session(session.id).await.unwrap()).unwrap();
    assert_eq!(export["schema_version"], 5);
    assert_eq!(export["images"].as_array().unwrap().len(), 2);
    assert_eq!(export["images"][0]["id"], first_id.to_string());
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(export["images"][0]["data"].as_str().unwrap())
            .unwrap(),
        first_image.data
    );
    reopened.delete_session(session.id).await.unwrap();
    assert!(matches!(
        reopened.image(session.id, first_id).await,
        Err(ChatError::ImageNotFound(_))
    ));
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM images WHERE session_id = ?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0, "conversation deletion cascades to image bytes");
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn exports_keep_attachment_names_and_pdf_page_counts() {
    let database = TestDb::new();
    let (backend, _requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let session = engine.create_session("Report".into()).await.unwrap();
    engine.stop(session.id).await.unwrap();
    let pdf = ImageInput {
        mime_type: PDF_MIME_TYPE.into(),
        data: b"%PDF-1.7 fixture".to_vec(),
        name: Some("report.pdf".into()),
        pages: Some(3),
    };

    engine
        .submit_with_images(
            session.id,
            "Summarize this".into(),
            InputMode::Queue,
            selection(),
            vec![pdf],
        )
        .await
        .unwrap();
    let export: serde_json::Value =
        serde_json::from_str(&engine.export_session(session.id).await.unwrap()).unwrap();

    assert_eq!(export["images"][0]["name"], "report.pdf");
    assert_eq!(export["images"][0]["pages"], 3);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_image_write_failure_rolls_back_input_and_journal_together() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let session = engine.create_session("Atomic input".into()).await.unwrap();
    let connection = database.connect();
    connection.execute_batch("CREATE TRIGGER reject_images BEFORE INSERT ON images BEGIN SELECT RAISE(ABORT, 'fixture image write failure'); END;").unwrap();

    let result = engine
        .submit_with_images(
            session.id,
            "Must not partially commit".into(),
            InputMode::Queue,
            selection(),
            vec![png(2, 2, 0)],
        )
        .await;

    assert!(matches!(result, Err(ChatError::Storage(_))));
    let state = engine.session(session.id).await.unwrap();
    assert!(state.messages.is_empty());
    assert!(state.pending.is_empty());
    assert!(requests.try_recv().is_err());
    let counts: (i64, i64) = connection
        .query_row(
            "SELECT (SELECT COUNT(*) FROM images), (SELECT COUNT(*) FROM events)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        counts,
        (0, 1),
        "only the original session-created event remains"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_images_are_rejected_before_acceptance() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let session = engine.create_session("Validation".into()).await.unwrap();
    let valid = png(2, 2, 4);
    let mut oversized = valid.clone();
    oversized.data.resize(MAX_IMAGE_BYTES + 1, 0);
    let invalid = [
        vec![ImageInput {
            mime_type: "image/jpeg".into(),
            data: valid.data.clone(),
            name: None,
            pages: None,
        }],
        vec![ImageInput {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
            name: None,
            pages: None,
        }],
        vec![png(MAX_IMAGE_DIMENSION + 1, 1, 0)],
        vec![oversized],
        vec![valid; MAX_IMAGES_PER_MESSAGE + 1],
    ];

    for images in invalid {
        assert!(
            engine
                .submit_with_images(
                    session.id,
                    "Invalid attachment".into(),
                    InputMode::Queue,
                    selection(),
                    images
                )
                .await
                .is_err()
        );
    }

    assert!(
        engine
            .session(session.id)
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    assert!(requests.try_recv().is_err());
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode(&[7; 12], 2, 2, ColorType::Rgb8.into())
        .unwrap();
    engine
        .submit_with_images(
            session.id,
            "JPEG screenshot".into(),
            InputMode::Queue,
            selection(),
            vec![ImageInput {
                mime_type: "image/jpeg".into(),
                data: jpeg.clone(),
                name: None,
                pages: None,
            }],
        )
        .await
        .unwrap();
    let jpeg_request = attempt(&requests).await;
    assert_eq!(jpeg_request.request.messages[0].images[0].data, jpeg);

    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn image_context_limit_summarizes_earlier_images_and_keeps_them_saved() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let events = engine.subscribe().await.unwrap();
    let session = engine.create_session("Image budget".into()).await.unwrap();
    let mut image = png(1, 1, 0);
    image.data.resize(MAX_IMAGE_BYTES, 0);

    engine
        .submit_with_images(
            session.id,
            "First".into(),
            InputMode::Queue,
            selection(),
            vec![image; MAX_IMAGES_PER_MESSAGE],
        )
        .await
        .unwrap();
    let first = attempt(&requests).await;
    assert_eq!(first.request.messages[0].images.len(), 4);
    complete(&first).await;
    changed(&events, |state| state.pending.is_empty()).await;
    engine
        .submit_with_images(
            session.id,
            "Next".into(),
            InputMode::Queue,
            selection(),
            vec![png(1, 1, 1)],
        )
        .await
        .unwrap();

    let summarizing = attempt(&requests).await;
    let transcript = &summarizing.request.messages[1];
    assert!(
        summarizing.request.messages[0]
            .content
            .contains("compact a conversation")
    );
    assert!(transcript.content.contains("[4 images attached]"));
    assert!(
        summarizing
            .request
            .messages
            .iter()
            .all(|message| message.images.is_empty()),
        "the summarizing request carries no image bytes"
    );
    summarizing
        .output
        .send(Ok(StreamEvent::TextDelta(
            "Four screenshots were shared.".into(),
        )))
        .await
        .unwrap();
    complete(&summarizing).await;

    let reply = attempt(&requests).await;
    let images: usize = reply
        .request
        .messages
        .iter()
        .map(|message| message.images.len())
        .sum();
    assert_eq!(
        images, 1,
        "only the new image is replayed after summarizing"
    );
    assert!(
        reply
            .request
            .messages
            .iter()
            .any(|message| message.content.contains("Four screenshots were shared."))
    );
    complete(&reply).await;
    let finished = changed(&events, |state| state.pending.is_empty()).await;

    assert_eq!(finished.compactions.len(), 1);
    assert_eq!(
        finished
            .messages
            .iter()
            .map(|message| message.images.len())
            .sum::<usize>(),
        5,
        "summarized images remain saved with their messages"
    );
    assert!(finished.last_error.is_none());
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_withdrawn_queued_input_leaves_no_text_or_image_in_storage_or_export() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend.clone(), &Handle::current())
        .await
        .unwrap();
    let session = engine.create_session("Withdrawal".into()).await.unwrap();
    let image = png(4, 4, 201);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&image.data);

    engine
        .submit(
            session.id,
            "Kept question".into(),
            InputMode::Queue,
            selection(),
        )
        .await
        .unwrap();
    let running = attempt(&requests).await;
    let queued = engine
        .submit_with_images(
            session.id,
            "first-secret-draft".into(),
            InputMode::Queue,
            selection(),
            vec![image],
        )
        .await
        .unwrap();
    engine
        .edit_pending(session.id, queued.message_id, "second-secret-draft".into())
        .await
        .unwrap();
    let withdrawn = engine
        .remove_queued(session.id, queued.message_id)
        .await
        .unwrap();

    let export = engine.export_session(session.id).await.unwrap();
    assert!(!export.contains("secret-draft"), "{export}");
    assert!(!export.contains(&encoded));
    let rows: i64 = database
        .connect()
        .query_row(
            "SELECT COUNT(*) FROM images WHERE session_id = ?1",
            [session.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "the withdrawn input's image rows are deleted");

    let export: serde_json::Value = serde_json::from_str(&export).unwrap();
    let withdrawals: Vec<&str> = export["journal"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["withdrawn"] == true)
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(withdrawals, ["accepted", "edited"]);
    assert!(
        withdrawn
            .messages
            .iter()
            .all(|message| message.id != queued.message_id)
    );

    drop(running);
    engine.shutdown().await.unwrap();

    let reopened = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let recovered = reopened.session(session.id).await.unwrap();
    reopened.shutdown().await.unwrap();

    assert_eq!(recovered.messages[0].content, "Kept question");
    assert!(
        recovered
            .messages
            .iter()
            .all(|message| message.id != queued.message_id)
    );
    assert_eq!(recovered.pending.len(), 1, "only the kept question waits");
}

/// A PDF just over half the shared attachment budget, so two never fit one request.
fn large_pdf() -> ImageInput {
    let mut data = b"%PDF-1.7 ".to_vec();
    data.resize(MAX_CONTEXT_IMAGE_BYTES / 2 + 1, b' ');

    ImageInput {
        mime_type: PDF_MIME_TYPE.into(),
        data,
        name: Some("large.pdf".into()),
        pages: Some(1),
    }
}

#[tokio::test]
async fn a_message_whose_attachments_never_fit_one_request_is_refused() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let session = engine.create_session("Too large".into()).await.unwrap();

    let refused = engine
        .submit_with_images(
            session.id,
            "Compare these".into(),
            InputMode::Queue,
            selection(),
            vec![large_pdf(), large_pdf()],
        )
        .await;

    assert!(matches!(
        refused,
        Err(ChatError::AttachmentsTooLarge { maximum, .. }) if maximum == MAX_CONTEXT_IMAGE_BYTES
    ));
    let unchanged = engine.session(session.id).await.unwrap();
    assert!(unchanged.messages.is_empty() && unchanged.pending.is_empty());
    let stored: i64 = database
        .connect()
        .query_row("SELECT COUNT(*) FROM images", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, 0, "nothing that can never be sent is kept");
    assert!(requests.is_empty());
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_steered_batch_too_large_to_send_pauses_without_advising_a_new_conversation() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let events = engine.subscribe().await.unwrap();
    let session = engine.create_session("Steered".into()).await.unwrap();
    engine
        .submit_with_images(
            session.id,
            "First file".into(),
            InputMode::Queue,
            selection(),
            vec![large_pdf()],
        )
        .await
        .unwrap();
    attempt(&requests).await;

    engine
        .submit_with_images(
            session.id,
            "Second file".into(),
            InputMode::Steer,
            selection(),
            vec![large_pdf()],
        )
        .await
        .unwrap();

    let blocked = changed(&events, |snapshot| snapshot.last_error.is_some()).await;
    assert!(blocked.paused);
    assert_eq!(blocked.pending.len(), 2, "both inputs stay queued");
    let error = blocked.last_error.unwrap();
    assert!(error.contains("send fewer or smaller files"), "{error}");
    assert!(!error.contains("new conversation"), "{error}");
    assert!(requests.is_empty(), "nothing was sent");
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_pdf_too_long_for_the_model_pauses_without_advising_a_new_conversation() {
    let database = TestDb::new();
    let (backend, requests) = backend();
    let engine = ChatEngine::open(&database.0, backend, &Handle::current())
        .await
        .unwrap();
    let events = engine.subscribe().await.unwrap();
    let session = engine.create_session("Long PDF".into()).await.unwrap();

    engine
        .submit_with_images(
            session.id,
            "Summarize this".into(),
            InputMode::Queue,
            selection(),
            vec![ImageInput {
                mime_type: PDF_MIME_TYPE.into(),
                data: b"%PDF-1.7 long".to_vec(),
                name: Some("long.pdf".into()),
                pages: Some(40),
            }],
        )
        .await
        .unwrap();

    let blocked = changed(&events, |snapshot| snapshot.last_error.is_some()).await;
    assert!(blocked.paused);
    assert_eq!(blocked.pending.len(), 1, "the input stays queued");
    let error = blocked.last_error.unwrap();
    assert!(error.contains("message is too large"), "{error}");
    assert!(!error.contains("new conversation"), "{error}");
    assert!(requests.is_empty(), "nothing was sent");
    engine.shutdown().await.unwrap();
}
