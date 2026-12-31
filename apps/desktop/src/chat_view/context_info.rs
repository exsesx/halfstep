//! What the context screen tells about a conversation: the models that answered
//! and what it holds, counted by kind.

use std::collections::HashSet;

use gpui_kit::component::{
    ActiveTheme, Sizable, h_flex,
    hover_card::HoverCard,
    label::Label,
    table::{Table, TableBody, TableCell, TableRow},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, IntoElement, ParentElement, SharedString, Styled, div, prelude::*, relative,
};
use halfstep_core::{Message, MessageStatus, ModelSelection, Role, SessionSnapshot, split_message};

use super::{attachments, counted, in_transcript};
use crate::{appearance::UiMetrics, model_names};

/// A model that answered in the conversation, with how many replies it wrote.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ModelUse {
    pub name: String,
    pub replies: usize,
}

/// The conversation's models and contents, as counts.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ConversationInfo {
    /// In the order they first answered.
    pub models: Vec<ModelUse>,
    pub messages: usize,
    pub images: usize,
    pub screenshots: usize,
    pub pdfs: usize,
    pub code_files: usize,
    pub text_files: usize,
    pub pasted_texts: usize,
}

impl ConversationInfo {
    pub(super) fn new(session: &SessionSnapshot) -> Self {
        let mut info = Self::default();
        let mut replies = HashSet::with_capacity(session.runs.len());

        for message in session
            .messages
            .iter()
            .filter(|message| in_transcript(session, message))
        {
            info.messages += 1;

            if is_reply(message) {
                replies.insert(message.id);
            }

            for image in &message.images {
                // Only captures are named so; earlier images carry no name.
                if image.is_pdf() {
                    info.pdfs += 1;
                } else if image.name.as_deref() == Some("Screenshot") {
                    info.screenshots += 1;
                } else {
                    info.images += 1;
                }
            }
            if message.role != Role::User {
                continue;
            }

            for text in split_message(&message.content).attachments {
                match attachments::text_kind(&text.name, text.text) {
                    attachments::TextKind::Pasted => info.pasted_texts += 1,
                    attachments::TextKind::Code => info.code_files += 1,
                    attachments::TextKind::Prose => info.text_files += 1,
                }
            }
        }

        for run in &session.runs {
            if !replies.contains(&run.assistant_id) {
                continue;
            }

            let name = model_label(&run.selection);
            match info.models.iter_mut().find(|model| model.name == name) {
                Some(model) => model.replies += 1,
                None => info.models.push(ModelUse { name, replies: 1 }),
            }
        }

        info
    }

    /// Label and value rows, leaving out kinds the conversation has none of.
    fn rows(&self) -> Vec<(&'static str, String)> {
        let counts = [
            ("Images", self.images),
            ("Screenshots", self.screenshots),
            ("PDFs", self.pdfs),
            ("Code files", self.code_files),
            ("Text files", self.text_files),
            ("Pasted text", self.pasted_texts),
        ];

        std::iter::once(("Messages", self.messages.to_string()))
            .chain(
                counts
                    .into_iter()
                    .filter(|(_, count)| *count > 0)
                    .map(|(label, count)| (label, count.to_string())),
            )
            .collect()
    }
}

/// Count the streaming placeholder, but not a status notice without an answer.
fn is_reply(message: &Message) -> bool {
    message.role == Role::Assistant
        && (message.status == MessageStatus::Streaming
            || !message.content.trim().is_empty()
            || !message.images.is_empty())
}

fn model_label(selection: &ModelSelection) -> String {
    format!(
        "{} · {}",
        selection.provider.display_name(),
        model_names::display_name(selection)
    )
}

/// The facts as a bordered Kit table, labels left and values right: the models
/// first, then the counts, then `extra` rows. Several models read "Multiple", and
/// hovering lists each with its replies.
pub(super) fn render(
    info: &ConversationInfo,
    extra: Vec<(&'static str, String)>,
    cx: &App,
) -> AnyElement {
    let label_cell = |label: &'static str| {
        TableCell::new()
            .w(relative(0.4))
            .text_color(cx.theme().muted_foreground)
            .child(label)
    };
    let models = match info.models.as_slice() {
        [] => None,
        [only] => Some(
            Label::new(only.name.clone())
                .id("context-info-model")
                .selectable(true)
                .text_right()
                .into_any_element(),
        ),
        several => {
            let list = several
                .iter()
                .map(|model| {
                    (
                        model.name.clone(),
                        counted(model.replies, "reply", "replies"),
                    )
                })
                .collect::<Vec<_>>();
            let summary = several
                .iter()
                .map(|model| model.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");

            Some(
                HoverCard::new("context-models")
                    .trigger(
                        div()
                            .id("context-models-trigger")
                            .debug_selector(|| "context-models".to_owned())
                            .aria_label(format!("Multiple models: {summary}"))
                            .underline()
                            .text_decoration_color(cx.theme().border)
                            .child(format!("Multiple ({})", several.len())),
                    )
                    .content(move |_, _, cx| {
                        let spacing = UiMetrics::read(cx).spacing(12.);

                        v_flex()
                            .text_sm()
                            .gap_1()
                            .children(list.iter().map(|(name, replies)| {
                                h_flex()
                                    .justify_between()
                                    .gap(spacing)
                                    .child(name.clone())
                                    .child(
                                        div()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(replies.clone()),
                                    )
                            }))
                    })
                    .into_any_element(),
            )
        }
    };
    let rows = models
        .map(|value| {
            TableRow::new()
                .child(label_cell(if info.models.len() > 1 {
                    "Models"
                } else {
                    "Model"
                }))
                .child(TableCell::new().text_right().child(value))
        })
        .into_iter()
        .chain(info.rows().into_iter().chain(extra).map(|(label, value)| {
            TableRow::new().child(label_cell(label)).child(
                TableCell::new().text_right().child(
                    Label::new(value)
                        .id(SharedString::from(format!("context-info-value-{label}")))
                        .selectable(true)
                        .text_right(),
                ),
            )
        }));

    let metrics = UiMetrics::read(cx);

    // As much room between the section title and the table's edge as between
    // a title and a settings row's label text, which its line box insets a
    // few points below the row's own 10 pt padding.
    Table::new()
        .small()
        .mt(metrics.spacing(14.5))
        .mb(metrics.spacing(10.))
        .accessibility_id("context.info")
        .accessibility_label("Conversation info")
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
        .child(TableBody::new().children(rows))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(messages: serde_json::Value, runs: serde_json::Value) -> SessionSnapshot {
        crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Info",
            "messages": messages,
            "runs": runs
        }))
    }

    fn attempts(replies: &[(&str, &str, &str, &str)]) -> SessionSnapshot {
        use serde_json::json;

        let input = "00000000-0000-0000-0000-000000000001";
        let mut messages = vec![json!({
            "id": input, "role": "User", "content": "Explain this.",
            "status": "Complete", "created_at_ms": 0, "run_id": null
        })];
        let mut runs = Vec::new();

        for (index, (model, status, message_status, content)) in replies.iter().enumerate() {
            let run = format!("00000000-0000-0000-0001-{index:012}");
            let assistant = format!("00000000-0000-0000-0002-{index:012}");
            messages.push(json!({
                "id": assistant, "run_id": run, "role": "Assistant",
                "status": message_status, "content": content, "created_at_ms": index + 1
            }));
            runs.push(json!({
                "id": run, "input_id": input, "assistant_id": assistant,
                "selection": {"provider": "OpenAi", "model": model}, "status": status,
                "context": {
                    "working_state_sources": [], "utf8_bytes": 20,
                    "budget_bytes": 1000, "resumed_partial": index > 0
                }
            }));
        }

        session(messages.into(), runs.into())
    }

    #[test]
    fn partial_replies_count_in_first_answer_order_across_retries() {
        let session = attempts(&[
            ("alpha", "Failed", "Failed", "The first step"),
            ("beta", "Stopped", "Interrupted", "Another approach"),
            ("alpha", "Complete", "Complete", "Here is the answer."),
        ]);

        let info = ConversationInfo::new(&session);

        assert_eq!(info.messages, 4);
        assert_eq!(
            info.models,
            [
                ModelUse {
                    name: "OpenAI API · alpha".to_owned(),
                    replies: 2
                },
                ModelUse {
                    name: "OpenAI API · beta".to_owned(),
                    replies: 1
                },
            ]
        );
    }

    #[test]
    fn a_stop_before_the_first_word_and_an_error_alone_are_not_replies() {
        let session = attempts(&[
            ("alpha", "Stopped", "Interrupted", ""),
            ("beta", "Failed", "Failed", ""),
            ("gamma", "Failed", "Failed", " \n\t"),
            ("delta", "Stopped", "Interrupted", " \n\t"),
        ]);

        let info = ConversationInfo::new(&session);

        assert_eq!(
            info.messages, 4,
            "only the empty stop is hidden; status notices stay visible"
        );
        assert!(info.models.is_empty());
    }

    #[test]
    fn the_visible_streaming_placeholder_counts_as_the_current_reply() {
        let session = attempts(&[("alpha", "Running", "Streaming", "")]);

        let info = ConversationInfo::new(&session);

        assert_eq!(info.messages, 2);
        assert!(matches!(
            info.models.as_slice(),
            [ModelUse { replies: 1, .. }]
        ));
    }

    #[test]
    fn counts_contents_by_kind() {
        let image = |id: u8, name: Option<&str>| {
            serde_json::json!({
                "id": format!("00000000-0000-0000-0000-0000000000a{id}"),
                "mime_type": "image/png", "width": 1, "height": 1, "byte_len": 1,
                "name": name
            })
        };
        let content = halfstep_core::compose_message(
            [("main.rs", "fn main() {}"), ("notes.txt", "remember")],
            "What does this do?",
        );
        let session = session(
            serde_json::json!([
                {
                    "id": "00000000-0000-0000-0000-000000000002",
                    "role": "User", "content": content, "status": "Complete",
                    "created_at_ms": 0, "run_id": null,
                    "images": [image(1, Some("Screenshot")), image(2, Some("cat.jpg")), image(3, None)]
                },
                {
                    "id": "00000000-0000-0000-0000-000000000003",
                    "role": "Assistant", "content": "It prints nothing.", "status": "Complete",
                    "created_at_ms": 0, "run_id": null
                }
            ]),
            serde_json::json!([]),
        );

        let info = ConversationInfo::new(&session);

        assert_eq!(info.messages, 2);
        assert_eq!((info.images, info.screenshots), (2, 1));
        assert_eq!(
            (info.code_files, info.text_files, info.pasted_texts),
            (1, 1, 0)
        );
        assert_eq!(
            info.rows(),
            [
                ("Messages", "2".to_owned()),
                ("Images", "2".to_owned()),
                ("Screenshots", "1".to_owned()),
                ("Code files", "1".to_owned()),
                ("Text files", "1".to_owned()),
            ]
        );
    }
}
