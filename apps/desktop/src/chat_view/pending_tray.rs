//! Messages waiting for their turn, shown above the composer rather than in the
//! transcript, where they would read as already sent.

use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, Size,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Escape, InputEvent, Textarea, TextareaState},
    menu::{DropdownMenu, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Entity, Subscription, Window, assets, div,
    prelude::*,
};
use halfstep_core::{
    ChatError, Message, MessageId, SessionId, SessionSnapshot, compose_message,
    describe_attachments, split_message,
};

use super::{ChatView, attachments::PendingText, is_queued};
use crate::{
    SendAlternate, SendMessage,
    appearance::UiMetrics,
    composer_keys::{self, HintItem, ReplyState},
    icon_button,
    settings::{Density, SendMode},
    tooltips::tooltip,
    ui_kit,
};

/// Longest single-line preview kept for a tray row; the row truncates it anyway.
const PREVIEW_CHARACTERS: usize = 200;

/// The one queued message being edited in place. The engine holds it meanwhile, so
/// no run takes it, or anything queued after it, before the edit is saved or canceled.
pub(super) struct QueuedEdit {
    session: SessionId,
    message: MessageId,
    pub(super) input: Entity<TextareaState>,
    /// The typed text when the edit began, so leaving it unchanged saves nothing.
    original: String,
    /// The message's attached text as (name, text); the edit changes only what was typed.
    attached: Vec<(String, String)>,
    /// Set while the edit is being saved, so the field's blur after a screen change
    /// does not save it again.
    saving: bool,
    _events: Subscription,
}

impl QueuedEdit {
    pub(super) fn message(&self) -> MessageId {
        self.message
    }
}

/// Rows for the tray, in queue order: every queued message, plus the one being
/// edited even if a run picked it up meanwhile, so the edit is not lost.
pub(super) fn tray_messages(
    session: &SessionSnapshot,
    editing: Option<MessageId>,
) -> Vec<&Message> {
    session
        .messages
        .iter()
        .filter(|message| is_queued(session, message.id) || editing == Some(message.id))
        .collect()
}

/// Gives a Kit button the glyph size of `ui_kit::icon_button`. The overflow button
/// needs a Kit button for its menu, and Steer has a label, so neither can use it.
/// Kit draws the glyph at three quarters of the size it is given.
fn sized_like_icon_buttons(button: Button, metrics: UiMetrics) -> Button {
    button.with_size(Size::Size(ui_kit::icon_glyph_size(metrics) / 0.75))
}

/// The typed message on one line, or a description of its attachments when it has none.
fn preview(message: &Message) -> String {
    let parts = split_message(&message.content);
    let text = parts.typed.split_whitespace().collect::<Vec<_>>().join(" ");

    match (
        text.is_empty(),
        parts.attachments.as_slice(),
        message.images.len(),
    ) {
        (false, _, _) => text.chars().take(PREVIEW_CHARACTERS).collect(),
        (true, [only], 0) => only.name.clone().into_owned(),
        (true, [], 1) if message.images[0].is_pdf() => message.images[0]
            .name
            .clone()
            .unwrap_or_else(|| "PDF".to_owned()),
        (true, [], 1) => "Image".to_owned(),
        (true, [], _) => describe_attachments(&message.images).unwrap_or_default(),
        (true, texts, images) => format!("{} attachments", texts.len() + images),
    }
}

impl ChatView {
    /// Whether the composer holds unsent text, images or attached text.
    pub(super) fn has_draft(&self, cx: &App) -> bool {
        !crate::ui_kit::rope_is_blank(self.input.read(cx).text())
            || !self.pending_images.is_empty()
            || !self.pending_texts.is_empty()
    }

    pub(super) fn begin_queued_edit(
        &mut self,
        message: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session, text, attached)) = self.snapshot.as_ref().and_then(|session| {
            session
                .messages
                .iter()
                .find(|candidate| candidate.id == message)
                .map(|candidate| {
                    let parts = split_message(&candidate.content);
                    let attached = parts
                        .attachments
                        .iter()
                        .map(|attachment| {
                            (
                                attachment.name.clone().into_owned(),
                                attachment.text.to_owned(),
                            )
                        })
                        .collect::<Vec<_>>();

                    (session.id, parts.typed.to_owned(), attached)
                })
        }) else {
            return;
        };
        // Return keys follow the composer's send setting through its bindings, which
        // the field's key context picks up; see `render_pending_tray`.
        let input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx).auto_grow(1, 6);
            state.set_value(text.clone(), window, cx);
            state
        });
        let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if let InputEvent::Blur = event {
                this.leave_queued_edit(window, cx);
            }
        });

        // Starting another edit replaces this one, and its hold; one row edits at a time.
        self.queued_edit = Some(QueuedEdit {
            session,
            message,
            input: input.clone(),
            original: text,
            attached,
            saving: false,
            _events: events,
        });
        if let Some(engine) = self.engine.clone() {
            cx.spawn_in(window, async move |view, cx| {
                let Err(error) = engine.hold_pending(session, message).await else {
                    return;
                };
                let _ = view.update_in(cx, |this, window, cx| {
                    if this
                        .queued_edit
                        .as_ref()
                        .is_some_and(|edit| edit.message == message)
                    {
                        this.queued_edit = None;
                    }
                    match error {
                        ChatError::AlreadySent => this.show_notice(
                            "Already sent; it can no longer be edited.",
                            window,
                            cx,
                        ),
                        error => this.error = Some(error.to_string()),
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        // Focus after the menu that may have started the edit restores its own focus.
        cx.defer_in(window, move |_, window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        cx.notify();
    }

    /// Ends an edit without saving and lets the queue continue.
    pub(super) fn cancel_queued_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.queued_edit.take() else {
            return;
        };

        if let Some(engine) = self.engine.clone() {
            self.report_failure(
                async move { engine.release_pending(edit.session, edit.message).await },
                cx,
            );
        }
        cx.notify();
    }

    /// Leaving the field keeps what was typed: changed text is saved, and text left
    /// as it was, or emptied, ends the edit with the message unchanged.
    pub(super) fn leave_queued_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.queued_edit.as_ref() else {
            return;
        };
        let typed = edit.input.read(cx).value();

        if typed.trim().is_empty() || typed.as_ref() == edit.original {
            self.cancel_queued_edit(cx);
        } else {
            self.save_queued_edit(window, cx);
        }
    }

    fn save_queued_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(edit), Some(engine), Some(session)) = (
            self.queued_edit.as_mut(),
            self.engine.clone(),
            self.snapshot.as_ref(),
        ) else {
            return;
        };
        if edit.saving {
            return;
        }
        edit.saving = true;
        let id = session.id;
        let message = edit.message;
        let typed = edit.input.read(cx).value().to_string();
        let text = compose_message(
            edit.attached
                .iter()
                .map(|(name, text)| (name.as_str(), text.as_str())),
            &typed,
        );
        self.error = None;
        cx.spawn_in(window, async move |view, cx| {
            let result = engine.edit_pending(id, message, text.clone()).await;
            let _ = view.update_in(cx, |this, window, cx| {
                let current = this
                    .queued_edit
                    .as_ref()
                    .is_some_and(|edit| edit.message == message);
                match result {
                    Ok(_) if current => this.queued_edit = None,
                    Ok(_) => {}
                    Err(ChatError::AlreadySent) => {
                        if current {
                            this.queued_edit = None;
                        }
                        this.keep_unsent_edit(&text, window, cx);
                    }
                    Err(error) => {
                        if let Some(edit) = this.queued_edit.as_mut().filter(|_| current) {
                            edit.saving = false;
                        }
                        this.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Keeps an edit that arrived after its message was sent; see [`Self::keep_text`].
    pub(super) fn keep_unsent_edit(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keep_text(
            text,
            "Already sent; your edit is in the composer.",
            "Already sent; your edit was copied.",
            window,
            cx,
        );
    }

    /// Puts `text` in the composer when it is empty, with its attached text as
    /// cards, otherwise on the clipboard whole, and says which.
    fn keep_text(
        &mut self,
        text: &str,
        in_composer: &'static str,
        copied: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_draft(cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
            self.show_notice(copied, window, cx);
        } else {
            let parts = split_message(text);
            let typed = parts.typed.to_owned();
            self.pending_texts
                .extend(parts.attachments.iter().map(PendingText::restored));
            self.input
                .update(cx, |input, cx| input.set_value(typed, window, cx));
            self.show_notice(in_composer, window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_pending_tray(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let metrics = UiMetrics::read(cx);
        let session = self.snapshot.as_ref()?;
        let editing = self.queued_edit.as_ref().map(|edit| edit.message);
        let messages = tray_messages(session, editing);

        if messages.is_empty() {
            return None;
        }

        let row_height = metrics.text(match metrics.density {
            Density::Comfortable => 30.,
            Density::Compact => 26.,
        });
        let muted = cx.theme().muted_foreground;
        let save_key = composer_keys::hint(self.send_mode, self.composer_mode, ReplyState::Idle)
            .first()
            .map_or("enter", |item| item.keystroke);
        let rows = messages
            .into_iter()
            .enumerate()
            .map(|(index, message)| {
                let id = message.id;
                let parts = split_message(&message.content);
                let text = parts.typed.to_owned();
                let attachments = message.images.len() + parts.attachments.len();
                let edit = self.queued_edit.as_ref().filter(|edit| edit.message == id);
                let owner = cx.weak_entity();

                h_flex()
                    .id(("queued", index))
                    .debug_selector(move || format!("queued-row-{index}"))
                    .w_full()
                    .min_h(row_height)
                    .px(metrics.spacing(8.))
                    .gap(metrics.spacing(6.))
                    .rounded_md()
                    .hover(|this| this.bg(cx.theme().secondary))
                    // The queue waits on this row while it is edited, so it stays marked.
                    .when(edit.is_some(), |this| this.bg(cx.theme().secondary))
                    .child(
                        Icon::new(assets::IconName::ListEnd)
                            .xsmall()
                            .text_color(muted)
                            .flex_none(),
                    )
                    .map(|this| match edit {
                        Some(edit) => this.child(
                            v_flex()
                                .debug_selector(|| "queued-edit".to_owned())
                                .flex_1()
                                .min_w_0()
                                .py(metrics.spacing(4.))
                                .key_context(match self.send_mode {
                                    SendMode::CommandEnter => "SendOnCommand",
                                    SendMode::Enter => "SendOnEnter",
                                })
                                .on_action(cx.listener(|this, _: &Escape, _, cx| {
                                    this.cancel_queued_edit(cx)
                                }))
                                .on_action(cx.listener(|this, _: &SendMessage, window, cx| {
                                    this.save_queued_edit(window, cx)
                                }))
                                .on_action(cx.listener(|this, _: &SendAlternate, window, cx| {
                                    this.save_queued_edit(window, cx)
                                }))
                                .child(
                                    Textarea::new(&edit.input)
                                        .with_size(metrics.control_size())
                                        .appearance(false)
                                        .bordered(false)
                                        .accessibility_id("pending.edit")
                                        .aria_label("Edit queued message"),
                                )
                                .child(self.render_key_hint(
                                    "queued-edit-hint",
                                    &[
                                        HintItem {
                                            keystroke: save_key,
                                            label: "save",
                                        },
                                        HintItem {
                                            keystroke: "escape",
                                            label: "cancel",
                                        },
                                    ],
                                    Some("Editing"),
                                    cx,
                                )),
                        ),
                        None => this.child(
                            div()
                                .id(("queued-text", index))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_sm()
                                .child(preview(message))
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if event.click_count() == 2 {
                                            this.begin_queued_edit(id, window, cx);
                                        }
                                    },
                                )),
                        ),
                    })
                    .when(attachments > 0, |this| {
                        this.child(
                            h_flex()
                                .flex_none()
                                .gap(metrics.spacing(2.))
                                .text_xs()
                                .text_color(muted)
                                .child(Icon::new(assets::IconName::Paperclip).xsmall())
                                .child(attachments.to_string()),
                        )
                    })
                    // Steering stops short of a held row, so it is offered once the edit ends.
                    .when(edit.is_none(), |this| {
                        this.child(
                            tooltip(
                                ("steer-queued-tooltip", index),
                                "Stop the current reply and answer this now",
                                sized_like_icon_buttons(
                                    Button::new(("steer-queued", index))
                                        .ghost()
                                        .icon(Icon::new(assets::IconName::CornerDownLeft)),
                                    metrics,
                                )
                                .h(ui_kit::icon_button_size(metrics))
                                .label("Steer")
                                .accessibility_id(format!("pending.steer-{index}"))
                                .accessibility_label(
                                    "Steer now: stop the current reply and answer this message",
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| this.steer_now(id, window, cx),
                                )),
                            )
                            .flex_none(),
                        )
                    })
                    .child(
                        icon_button(
                            ("remove-queued", index),
                            assets::IconName::Trash,
                            "Remove from queue",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.remove_queued(id, window, cx),
                        )),
                    )
                    .child(
                        tooltip(
                            ("queued-more-tooltip", index),
                            "More",
                            sized_like_icon_buttons(
                                Button::new(("queued-more", index))
                                    .ghost()
                                    .icon(Icon::new(assets::IconName::Ellipsis)),
                                metrics,
                            )
                            .size(ui_kit::icon_button_size(metrics))
                            .accessibility_id(format!("pending.more-{index}"))
                            .accessibility_label("More actions for queued message")
                            .dropdown_menu_with_anchor(
                                gpui_kit::Anchor::BottomRight,
                                move |menu, _, _| {
                                    let edit_owner = owner.clone();
                                    let copied = text.clone();
                                    menu.item(PopupMenuItem::new("Edit").on_click(
                                        move |_, window, cx| {
                                            let _ = edit_owner.update(cx, |this, cx| {
                                                this.begin_queued_edit(id, window, cx)
                                            });
                                        },
                                    ))
                                    .item(
                                        PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copied.clone(),
                                            ))
                                        }),
                                    )
                                },
                            ),
                        )
                        .flex_none(),
                    )
            })
            .collect::<Vec<_>>();

        Some(
            v_flex()
                .id("pending-tray")
                .debug_selector(|| "pending-tray".to_owned())
                .w_full()
                .p(metrics.spacing(2.))
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary.opacity(0.6))
                .children(rows)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
pub(super) mod tests {
    use halfstep_core::{ImageAttachment, SessionSnapshot};

    use super::*;

    /// Message 1 is answered by a running run; 3 and 4 wait in the queue.
    pub(in crate::chat_view) fn queued_session() -> SessionSnapshot {
        let message = |id: u8, role: &str, content: &str, status: &str| {
            serde_json::json!({
                "id": format!("00000000-0000-0000-0000-00000000000{id}"),
                "role": role,
                "content": content,
                "status": status,
                "created_at_ms": 0,
                "run_id": null
            })
        };
        let pending = |id: u8| {
            serde_json::json!({
                "message_id": format!("00000000-0000-0000-0000-00000000000{id}"),
                "selection": {"provider": "OpenAi", "model": "fixture"}
            })
        };

        crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000009",
            "title": "Queue fixture",
            "messages": [
                message(1, "User", "Running question", "Complete"),
                message(2, "Assistant", "Partial", "Streaming"),
                message(3, "User", "First\nqueued   message", "Complete"),
                message(4, "User", "Second queued", "Complete"),
            ],
            "pending": [pending(1), pending(3), pending(4)],
            "runs": [{
                "id": "00000000-0000-0000-0000-000000000008",
                "input_id": "00000000-0000-0000-0000-000000000001",
                "input_ids": ["00000000-0000-0000-0000-000000000001"],
                "assistant_id": "00000000-0000-0000-0000-000000000002",
                "selection": {"provider": "OpenAi", "model": "fixture"},
                "status": "Running",
                "error": null,
                "context": {
                    "message_count": 0,
                    "working_state_sources": [],
                    "utf8_bytes": 0,
                    "budget_bytes": 0,
                    "resumed_partial": false
                }
            }],
        }))
    }

    /// Starts a run for `input`, as the engine does when its turn comes.
    pub(in crate::chat_view) fn start_run(session: &mut SessionSnapshot, input: usize) {
        let mut run = session.runs[0].clone();
        run.status = halfstep_core::RunStatus::Complete;
        session.runs[0] = run.clone();
        session.pending.remove(0);
        run.input_id = session.messages[input].id;
        run.input_ids = vec![run.input_id];
        run.status = halfstep_core::RunStatus::Running;
        session.runs.push(run);
    }

    #[test]
    fn previews_fold_lines_and_describe_image_only_messages() {
        let session = queued_session();
        let image: ImageAttachment = serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-00000000000a",
            "mime_type": "image/png",
            "width": 1,
            "height": 1,
            "byte_len": 1
        }))
        .expect("valid image fixture");
        let mut image_only = session.messages[3].clone();
        image_only.content.clear();
        image_only.images = vec![image.clone()];

        assert_eq!(preview(&session.messages[2]), "First queued message");
        assert_eq!(preview(&image_only), "Image");

        image_only.images.push(image.clone());
        assert_eq!(preview(&image_only), "2 images");

        let pdf = ImageAttachment {
            mime_type: halfstep_core::PDF_MIME_TYPE.to_owned(),
            name: Some("report.pdf".to_owned()),
            ..image.clone()
        };
        image_only.images = vec![pdf.clone()];
        assert_eq!(preview(&image_only), "report.pdf", "a PDF is not an image");

        image_only.images.push(image);
        assert_eq!(preview(&image_only), "1 image and 1 PDF");
    }

    #[test]
    fn previews_show_typed_text_not_attached_text() {
        let mut message = queued_session().messages[3].clone();

        message.content = compose_message([("notes.md", "# Long notes")], "Sum it up\nplease");
        assert_eq!(preview(&message), "Sum it up please");

        message.content = compose_message([("notes.md", "# Long notes")], "");
        assert_eq!(preview(&message), "notes.md");

        message.content = compose_message([("a.md", "a"), ("b.md", "b")], "");
        assert_eq!(preview(&message), "2 attachments");
    }

    #[test]
    fn the_tray_lists_queued_messages_in_order_and_keeps_the_one_being_edited() {
        let mut session = queued_session();
        let ids = |messages: Vec<&Message>| messages.iter().map(|m| m.id).collect::<Vec<_>>();
        let third = session.messages[2].id;
        let fourth = session.messages[3].id;

        assert_eq!(ids(tray_messages(&session, None)), vec![third, fourth]);

        start_run(&mut session, 2);
        assert_eq!(ids(tray_messages(&session, None)), vec![fourth]);
        assert_eq!(
            ids(tray_messages(&session, Some(third))),
            vec![third, fourth],
            "an edit in progress keeps its row until it is saved or canceled"
        );
    }
}
