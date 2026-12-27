//! The journal: one record per committed change, plus streamed output checkpoints.
//!
//! Records are written once and never read back except output deltas, which replay
//! onto their snapshot and are deleted once a snapshot absorbs them. They exist for exports, so a record that copies a user's text
//! names where it keeps it, and withdrawing or replacing that text blanks every copy.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Compaction, Failure, InputMode, Message, MessageId, ModelSelection, Run, RunId, RunStatus,
    SessionSnapshot, WorkingState, WorkingStateKind,
};

/// A committed change, journaled with the snapshot it produced.
///
/// The JSON shape is part of every export, so variants and fields keep their names.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum JournalEvent {
    Created,
    Recovered {
        requires_resume: bool,
    },
    /// The text and images live in `message`; `title` is the first-line title taken
    /// from it. See [`WITHDRAWN`] and [`EDITED`].
    Accepted {
        message: Message,
        mode: InputMode,
        selection: ModelSelection,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Paused,
    Resumed {
        selection_override: Option<ModelSelection>,
    },
    Steered {
        message_id: MessageId,
    },
    Dequeued {
        message_id: MessageId,
        /// Tells the store that the withdrawal replaced the title, so it clears earlier
        /// copies. Never journaled or exported.
        #[serde(skip)]
        retitled: bool,
    },
    /// A queued input's replacement text, and the first-line title taken from it.
    Edited {
        message_id: MessageId,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// The pin's text is chosen from its source message, so it goes with it.
    Pinned {
        record: WorkingState,
    },
    Unpinned {
        source_message_id: MessageId,
    },
    /// The latest chat context; see [`CHAT_CONTEXT_REPLACED`].
    ChatContextSet {
        chat_context: Option<String>,
    },
    ContextBlocked {
        error: String,
        failure: Failure,
    },
    /// A reply could not start, so the queue paused.
    StartFailed {
        error: String,
        failure: Failure,
    },
    RunStarted {
        run: Run,
    },
    RunFinished {
        run_id: RunId,
        status: RunStatus,
        error: Option<String>,
        failure: Option<Failure>,
        message: Message,
    },
    CompactionStarted {
        through_run: RunId,
        source_bytes: usize,
    },
    Compacted {
        compaction: Compaction,
    },
    CompactionFailed {
        error: String,
        failure: Failure,
    },
    CompactionStopped,
    TitleSet {
        title: String,
        edited: bool,
    },
}

impl JournalEvent {
    /// Earlier records whose text this one replaces, and the input they are about.
    /// Committing this record clears them, so an export keeps only the latest text.
    pub(crate) fn supersedes(&self) -> Option<(&'static [Redaction], Option<MessageId>)> {
        match self {
            Self::Edited { message_id, .. } => Some((EDITED, Some(*message_id))),
            Self::Pinned { record } if record.kind == WorkingStateKind::Pin => {
                Some((&[PIN], Some(record.source_message_id)))
            }
            Self::Unpinned { source_message_id } => Some((&[PIN], Some(*source_message_id))),
            Self::ChatContextSet { .. } => Some((CHAT_CONTEXT_REPLACED, None)),
            _ => None,
        }
    }

    pub(crate) fn replaces_title(&self) -> bool {
        matches!(
            self,
            Self::TitleSet { .. }
                | Self::Accepted { title: Some(_), .. }
                | Self::Edited { title: Some(_), .. }
                | Self::Dequeued { retitled: true, .. }
        )
    }
}

/// Older builds kept replaced pins and titles. Walk one conversation newest first,
/// since an unpin ends a pin and a withdrawal can change the title without recording it.
///
/// Old snapshots can hold several active pins for one source. Each keeps only its newest
/// matching record, so replaced text stays hidden even when a later pin repeats it.
pub(crate) fn redact_legacy_history(journal: &mut [Value], session: &SessionSnapshot) {
    let mut active_pins: HashMap<String, HashMap<&str, usize>> = HashMap::new();
    let mut current_title = Some(session.title.as_str());

    for pin in &session.working_state {
        if pin.kind == WorkingStateKind::Pin {
            *active_pins
                .entry(pin.source_message_id.to_string())
                .or_default()
                .entry(&pin.content)
                .or_default() += 1;
        }
    }

    for event in journal.iter_mut().rev() {
        match event["kind"].as_str() {
            Some("unpinned") => {
                if let Some(source) = event["source_message_id"].as_str() {
                    active_pins.remove(source);
                }
            }
            Some("pinned") if matches!(event["record"]["kind"].as_str(), Some("Pin") | None) => {
                let record = &event["record"];
                let (Some(source), Some(content)) = (
                    record["source_message_id"].as_str(),
                    record["content"].as_str().filter(|text| !text.is_empty()),
                ) else {
                    continue;
                };

                match active_pins
                    .get_mut(source)
                    .and_then(|pins| pins.get_mut(content))
                {
                    Some(unmatched) if *unmatched > 0 => *unmatched -= 1,
                    _ => {
                        event["record"]["content"] = Value::from("");
                        event["superseded"] = Value::Bool(true);
                    }
                }
            }
            Some(kind @ ("title_set" | "accepted" | "edited" | "dequeued"))
                if event["title"].is_string() =>
            {
                if current_title.take() == event["title"].as_str() {
                    continue;
                }

                if kind == "title_set" {
                    event["title"] = Value::from("");
                    event["superseded"] = Value::Bool(true);
                } else if let Some(fields) = event.as_object_mut() {
                    fields.remove("title");
                }
            }
            _ => {}
        }
    }
}

/// Fields of earlier journal records to clear, and which records hold them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Redaction {
    /// The record's `kind`.
    pub kind: &'static str,
    /// Where the record names the message it copies, when it is about one.
    pub message_id: Option<&'static str>,
    /// Text fields set to the empty string, keeping the record's shape.
    pub blank: &'static [&'static str],
    /// Fields removed outright, such as image metadata and titles taken from text.
    pub remove: &'static [&'static str],
}

const PIN: Redaction = Redaction {
    kind: "pinned",
    message_id: Some("$.record.source_message_id"),
    blank: &["$.record.content"],
    remove: &[],
};

/// Every record that keeps a copy of a queued input's text, images, or a title taken
/// from it, so withdrawing the input leaves only that it was accepted and withdrawn.
pub(crate) const WITHDRAWN: &[Redaction] = &[
    Redaction {
        kind: "accepted",
        message_id: Some("$.message.id"),
        blank: &["$.message.content"],
        remove: &["$.message.images", "$.title"],
    },
    Redaction {
        kind: "edited",
        message_id: Some("$.message_id"),
        blank: &["$.content"],
        remove: &["$.title"],
    },
    PIN,
];

/// The copies of a queued input's text, and of a title taken from it, that editing
/// the input replaces. Its images stay.
pub(crate) const EDITED: &[Redaction] = &[
    Redaction {
        kind: "accepted",
        message_id: Some("$.message.id"),
        blank: &["$.message.content"],
        remove: &["$.title"],
    },
    Redaction {
        kind: "edited",
        message_id: Some("$.message_id"),
        blank: &["$.content"],
        remove: &["$.title"],
    },
];

/// Earlier chat context, which each change replaces whole.
pub(crate) const CHAT_CONTEXT_REPLACED: &[Redaction] = &[Redaction {
    kind: "chat_context_set",
    message_id: None,
    blank: &[],
    remove: &["$.chat_context"],
}];

/// Streamed assistant text journaled at a checkpoint, without rewriting the snapshot.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename = "output_delta")]
pub(crate) struct OutputDelta<'text> {
    pub run_id: RunId,
    #[serde(borrow)]
    pub text: std::borrow::Cow<'text, str>,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::store::Store;
    use crate::{FailureKind, ImageAttachment, ImageId, ImageInput, MessageStatus, Provider, Role};

    const SECRET: &str = "withdrawn-secret-text";

    fn selection() -> ModelSelection {
        ModelSelection {
            provider: Provider::OpenAi,
            model: "fixture".to_owned(),
            account_id: None,
            display_name: None,
        }
    }

    fn input() -> Message {
        Message {
            id: MessageId::new(),
            role: Role::User,
            content: SECRET.to_owned(),
            status: MessageStatus::Complete,
            created_at_ms: 0,
            run_id: None,
            images: vec![ImageAttachment {
                id: ImageId::new(),
                mime_type: "image/png".to_owned(),
                width: 1,
                height: 1,
                byte_len: 1,
                name: Some(SECRET.to_owned()),
                pages: None,
            }],
        }
    }

    /// One record of every kind, each about `message` where it can be. Matching
    /// without a wildcard makes a new kind decide whether it copies input text.
    fn every_kind(message: &Message) -> Vec<(JournalEvent, bool)> {
        let failure = Failure::local(FailureKind::Other);
        let run_id = RunId::new();
        let samples = vec![
            JournalEvent::Created,
            JournalEvent::Recovered {
                requires_resume: true,
            },
            JournalEvent::Accepted {
                message: message.clone(),
                mode: InputMode::Queue,
                selection: selection(),
                title: Some(SECRET.to_owned()),
            },
            JournalEvent::Paused,
            JournalEvent::Resumed {
                selection_override: None,
            },
            JournalEvent::Steered {
                message_id: message.id,
            },
            JournalEvent::Dequeued {
                message_id: message.id,
                retitled: false,
            },
            JournalEvent::Edited {
                message_id: message.id,
                content: SECRET.to_owned(),
                title: Some(SECRET.to_owned()),
            },
            JournalEvent::Pinned {
                record: WorkingState {
                    kind: WorkingStateKind::Pin,
                    source_message_id: message.id,
                    content: SECRET.to_owned(),
                },
            },
            JournalEvent::Pinned {
                record: WorkingState {
                    kind: WorkingStateKind::Correction,
                    source_message_id: message.id,
                    content: SECRET.to_owned(),
                },
            },
            JournalEvent::Unpinned {
                source_message_id: message.id,
            },
            JournalEvent::ChatContextSet {
                chat_context: Some("Unrelated".to_owned()),
            },
            JournalEvent::ContextBlocked {
                error: String::new(),
                failure,
            },
            JournalEvent::StartFailed {
                error: String::new(),
                failure,
            },
            JournalEvent::CompactionStarted {
                through_run: run_id,
                source_bytes: 0,
            },
            JournalEvent::CompactionFailed {
                error: String::new(),
                failure,
            },
            JournalEvent::CompactionStopped,
            JournalEvent::TitleSet {
                title: "Unrelated".to_owned(),
                edited: true,
            },
        ];

        samples
            .into_iter()
            .map(|event| {
                let copies_input = match &event {
                    JournalEvent::Accepted { .. }
                    | JournalEvent::Edited { .. }
                    | JournalEvent::Pinned { .. } => true,
                    // Runs, finished replies, and summaries are only written once an
                    // input started, and a started input cannot be withdrawn.
                    JournalEvent::Created
                    | JournalEvent::Recovered { .. }
                    | JournalEvent::Paused
                    | JournalEvent::Resumed { .. }
                    | JournalEvent::Steered { .. }
                    | JournalEvent::Dequeued { .. }
                    | JournalEvent::Unpinned { .. }
                    | JournalEvent::ChatContextSet { .. }
                    | JournalEvent::ContextBlocked { .. }
                    | JournalEvent::StartFailed { .. }
                    | JournalEvent::RunStarted { .. }
                    | JournalEvent::RunFinished { .. }
                    | JournalEvent::CompactionStarted { .. }
                    | JournalEvent::Compacted { .. }
                    | JournalEvent::CompactionFailed { .. }
                    | JournalEvent::CompactionStopped
                    | JournalEvent::TitleSet { .. } => false,
                };

                (event, copies_input)
            })
            .collect()
    }

    fn kind(event: &JournalEvent) -> String {
        serde_json::to_value(event).expect("encode")["kind"]
            .as_str()
            .expect("tagged")
            .to_owned()
    }

    /// `$.a.b` as the JSON pointer `/a/b`.
    fn pointer(path: &str) -> String {
        path.trim_start_matches('$').replace('.', "/")
    }

    #[test]
    fn redaction_paths_name_fields_their_records_have() {
        let message = input();

        for (event, _) in every_kind(&message) {
            let value = serde_json::to_value(&event).expect("encode");
            let kind = kind(&event);

            for redaction in WITHDRAWN
                .iter()
                .chain(EDITED)
                .chain(CHAT_CONTEXT_REPLACED)
                .filter(|redaction| redaction.kind == kind)
            {
                if let Some(path) = redaction.message_id {
                    assert_eq!(
                        value.pointer(&pointer(path)),
                        Some(&Value::String(message.id.to_string())),
                        "{kind} names its message at {path}"
                    );
                }

                for path in redaction.blank.iter().chain(redaction.remove) {
                    assert!(value.pointer(&pointer(path)).is_some(), "{kind} has {path}");
                }
            }
        }
    }

    #[test]
    fn withdrawing_an_input_blanks_every_record_that_copies_it() {
        let mut store = Store::open(Path::new(":memory:")).expect("in-memory store");
        let message = input();
        let mut session = SessionSnapshot::new("Journal".to_owned(), 0);
        store
            .commit(&session, &JournalEvent::Created)
            .expect("create");
        session.messages.push(message.clone());
        store
            .commit_with_images(
                &session,
                &JournalEvent::Paused,
                &message.images,
                &[ImageInput {
                    mime_type: "image/png".to_owned(),
                    data: vec![0],
                    name: None,
                    pages: None,
                }],
            )
            .expect("store image");
        let samples = every_kind(&message);

        for (event, copies_input) in &samples {
            if *copies_input {
                assert!(
                    WITHDRAWN
                        .iter()
                        .any(|redaction| redaction.kind == kind(event)),
                    "{} copies input text but withdrawal does not redact it",
                    kind(event)
                );
            }

            store.commit(&session, event).expect("journal sample");
        }

        session.messages.clear();
        store
            .withdraw(
                &session,
                &JournalEvent::Dequeued {
                    message_id: message.id,
                    retitled: true,
                },
                &message,
            )
            .expect("withdraw");

        let export = store.export(session.id).expect("export");
        assert!(!export.contains(SECRET), "{export}");
        let export: Value = serde_json::from_str(&export).expect("export JSON");
        let pin = export["journal"]
            .as_array()
            .expect("journal")
            .iter()
            .find(|event| event["kind"] == "pinned")
            .expect("retained pin record");
        assert_eq!(pin["withdrawn"], true);
        assert_eq!(pin["superseded"], true);
    }

    #[test]
    fn replaced_text_leaves_only_the_latest_copy() {
        let mut store = Store::open(Path::new(":memory:")).expect("in-memory store");
        let mut message = input();
        message.images.clear();
        let mut session = SessionSnapshot::new("Journal".to_owned(), 0);
        let mut latest = message.clone();
        latest.content = "latest-edit".to_owned();
        session.messages.push(latest);
        session.chat_context = Some("latest-context".to_owned());
        let edit = |content: &str| JournalEvent::Edited {
            message_id: message.id,
            content: content.to_owned(),
            title: None,
        };
        let context = |text: &str| JournalEvent::ChatContextSet {
            chat_context: Some(text.to_owned()),
        };

        for event in [
            JournalEvent::Accepted {
                message: message.clone(),
                mode: InputMode::Queue,
                selection: selection(),
                title: Some(SECRET.to_owned()),
            },
            edit("first-replaced-edit"),
            edit("latest-edit"),
            context("first-replaced-context"),
            context("latest-context"),
        ] {
            store.commit(&session, &event).expect("journal");
        }

        let export = store.export(session.id).expect("export");
        assert!(!export.contains(SECRET), "{export}");
        assert!(!export.contains("first-replaced"), "{export}");
        assert!(export.contains("latest-edit"));
        assert!(export.contains("latest-context"));
    }
}
