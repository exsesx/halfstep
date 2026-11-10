//! What a conversation is for, written on its Context screen and sent before every
//! later reply in it.

use std::collections::HashMap;

use gpui_kit::Focusable as _;
use gpui_kit::component::{
    Sizable,
    input::{InputEvent, Textarea, TextareaState},
};
use gpui_kit::{AnyElement, App, Context, Entity, Subscription, Window, prelude::*};
use halfstep_core::{ChatError, MAX_INSTRUCTIONS_BYTES, SessionId};

use super::{ChatView, Screen, history};
use crate::appearance::UiMetrics;

// Kit draws a placeholder without wrapping, so it breaks its own lines.
const PLACEHOLDER: &str =
    "For example: I'm migrating a Go service from Postgres 15 to 17.\nFlag breaking changes and skip basics.";

/// The chat context field, loaded from the conversation when the Context screen
/// opens and saved when it loses focus.
pub(super) struct ChatContextEditor {
    input: Entity<TextareaState>,
    session: Option<SessionId>,
    /// That conversation's context as last loaded or saved, so an edit already saved
    /// is not sent again after the conversation changes; deleting it clears `session`.
    saved: String,
    /// Edits that could not be saved, kept per conversation while another
    /// conversation's Context is open, until saved or the conversation is deleted.
    drafts: HashMap<SessionId, String>,
    _events: Subscription,
}

impl ChatContextEditor {
    pub(super) fn new(window: &mut Window, cx: &mut Context<ChatView>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder(PLACEHOLDER)
        });
        let events = cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::Blur => this.save_chat_context(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });

        Self {
            input,
            session: None,
            saved: String::new(),
            drafts: HashMap::new(),
            _events: events,
        }
    }
}

impl ChatView {
    /// Shows the Context screen with the open conversation's saved chat context, or
    /// with its edit that could not be saved, so the edit can be shortened.
    pub(super) fn open_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.snapshot else {
            return;
        };
        let id = session.id;
        let text = session.chat_context.clone().unwrap_or_default();
        let keeps_edit =
            self.chat_context.session == Some(id) && self.unsaved_chat_context(cx).is_some();

        self.stop_dictation(cx);
        if !keeps_edit {
            if let Some((other, edit)) = self.unsaved_chat_context(cx) {
                self.chat_context.drafts.insert(other, edit);
            }
            let shown = self
                .chat_context
                .drafts
                .remove(&id)
                .unwrap_or_else(|| text.clone());
            self.chat_context.session = Some(id);
            self.chat_context.saved = text.trim().to_owned();
            self.chat_context
                .input
                .update(cx, |input, cx| input.set_value(shown, window, cx));
        }
        self.screen = Screen::Context;
        cx.notify();
    }

    /// The field's text when it differs from what was last loaded or saved.
    fn unsaved_chat_context(&self, cx: &App) -> Option<(SessionId, String)> {
        let id = self.chat_context.session?;
        let text = self.chat_context.input.read(cx).value().trim().to_owned();

        (text != self.chat_context.saved).then_some((id, text))
    }

    /// Forgets a deleted conversation: its kept edit, and the field's tie to it.
    pub(super) fn forget_chat_context(&mut self, deleted: SessionId) {
        self.chat_context.drafts.remove(&deleted);
        if self.chat_context.session == Some(deleted) {
            self.chat_context.session = None;
        }
    }

    /// Every edit not yet saved: the field's, then those kept for other conversations.
    fn unsaved_chat_contexts(&self, cx: &App) -> Vec<(SessionId, String)> {
        let field = self.unsaved_chat_context(cx);
        let kept = self
            .chat_context
            .drafts
            .iter()
            .map(|(id, text)| (*id, text.clone()));

        field.into_iter().chain(kept).collect()
    }

    /// Conversations with a Context edit not yet saved, which the list keeps showing.
    pub(super) fn unsaved_context_sessions(&self, cx: &App) -> Vec<SessionId> {
        let field = self
            .chat_context
            .session
            .filter(|_| self.unsaved_chat_context(cx).is_some());

        field
            .into_iter()
            .chain(self.chat_context.drafts.keys().copied())
            .collect()
    }

    /// Drops the Context limit row, which Quit's own message replaces.
    pub(crate) fn clear_context_limit_error(&mut self, cx: &mut Context<Self>) {
        if self.error.as_deref() == Some(context_limit_message().as_str()) {
            self.error = None;
            cx.notify();
        }
    }

    /// The title of a conversation whose edit is too long to save, which Quit must
    /// not drop.
    pub(crate) fn chat_context_too_long(&self, cx: &App) -> Option<String> {
        let (id, _) = self
            .unsaved_chat_contexts(cx)
            .into_iter()
            .find(|(_, text)| text.len() > MAX_INSTRUCTIONS_BYTES)?;
        let title = self
            .sessions
            .iter()
            .find(|session| session.id == id)
            .map(|session| session.title.clone())
            .or_else(|| {
                self.snapshot
                    .as_ref()
                    .filter(|session| session.id == id)
                    .map(|session| session.title.clone())
            });

        Some(title.unwrap_or_else(|| history::UNTITLED.to_owned()))
    }

    /// Saves the field when it differs from what was last loaded or saved.
    fn save_chat_context(&mut self, cx: &mut Context<Self>) {
        let too_long = context_limit_message();
        let unsaved = self.unsaved_chat_context(cx);

        if unsaved
            .as_ref()
            .is_some_and(|(_, text)| text.len() > MAX_INSTRUCTIONS_BYTES)
        {
            self.error = Some(too_long);
            cx.notify();

            return;
        }
        if self.error.as_ref() == Some(&too_long) {
            self.error = None;
            cx.notify();
        }
        let Some((id, text)) = unsaved else {
            return;
        };
        let Some(engine) = self.engine.clone() else {
            return;
        };

        // The saved conversation arrives as an engine event, like other changes.
        cx.spawn(async move |view, cx| {
            let result = engine.set_chat_context(id, Some(text.clone())).await;
            let _ = view.update(cx, |this, cx| {
                match result {
                    Ok(_) if this.chat_context.session == Some(id) => {
                        this.chat_context.saved = text;
                    }
                    // Moved aside while saving, when another Context opened.
                    Ok(_) => {
                        if this.chat_context.drafts.get(&id) == Some(&text) {
                            this.chat_context.drafts.remove(&id);
                        }
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stops the engine for quitting. Quitting does not blur the field, so its edit
    /// is saved first. `close` closes even when saving fails; otherwise a failure
    /// keeps the engine open so quitting again can still save.
    pub(crate) fn stop_engine(
        &self,
        close: bool,
        cx: &App,
    ) -> impl Future<Output = Result<(), ChatError>> + use<> {
        let engine = self.engine.clone();
        // Quit stops for an edit too long to save; quitting without saving drops it.
        let edits: Vec<_> = self
            .unsaved_chat_contexts(cx)
            .into_iter()
            .filter(|(_, text)| text.len() <= MAX_INSTRUCTIONS_BYTES)
            .collect();

        async move {
            let Some(engine) = engine else {
                return Ok(());
            };
            let mut saved = Ok(());
            for (id, text) in edits {
                let result = engine.set_chat_context(id, Some(text)).await.map(drop);
                saved = saved.and(result);
            }

            if close {
                let closed = engine.close().await;

                return saved.and(closed);
            }
            saved?;

            engine.shutdown().await
        }
    }

    pub(super) fn render_chat_context(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ring = crate::ui_kit::keyboard_focused(
            "chat-context-focus",
            &self.chat_context.input.focus_handle(cx),
            window,
            cx,
        );
        let metrics = UiMetrics::read(cx);
        let size = self.chat_context.input.read(cx).value().trim().len();

        crate::ui_kit::setting_row(
            "Chat context",
            "Every reply in this conversation sees this. Changes apply from the next reply.",
            Some(crate::ui_kit::size_counter(
                size,
                MAX_INSTRUCTIONS_BYTES,
                cx,
            )),
            cx,
        )
        .child(crate::ui_kit::framed_field(
            Textarea::new(&self.chat_context.input)
                .with_size(metrics.control_size())
                .bordered(false)
                .disabled(self.busy)
                .aria_label("Chat context"),
            ring,
            cx,
        ))
        .into_any_element()
    }

    /// Whether the open conversation has chat context, which the toolbar shows.
    pub(super) fn has_chat_context(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|session| session.chat_context.is_some())
    }
}

fn context_limit_message() -> String {
    format!(
        "Chat context is limited to {} KB and was not saved.",
        MAX_INSTRUCTIONS_BYTES / 1024
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_view::alignment_tests::fixture;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_kit::{AppContext, Bounds, Point, WindowBounds, WindowOptions, px, size};

    #[gpui::test]
    fn the_context_screen_shows_the_saved_chat_context(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(440.), px(800.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        let mut view = fixture(window, cx);
                        if let Some(session) = &mut view.snapshot {
                            session.chat_context = Some("Postgres 17 migration".to_owned());
                        }

                        view
                    })
                },
            )
            .expect("open chat context fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| chat.open_context(window, cx));
        });
        window_cx.update(|window, cx| window.draw(cx).clear(cx));

        window_cx.update(|_, cx| {
            let chat = view.read(cx);

            assert!(matches!(chat.screen, Screen::Context));
            assert!(chat.has_chat_context());
            assert_eq!(
                chat.chat_context.input.read(cx).value().as_ref(),
                "Postgres 17 migration"
            );
        });

        // Text that matches what was loaded is not an edit, even after the
        // conversation is no longer open.
        window_cx.update(|_, cx| view.update(cx, |chat, _| chat.snapshot = None));
        window_cx.update(|_, cx| assert!(view.read(cx).unsaved_chat_context(cx).is_none()));

        let edit = |text: String, window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| {
                view.update(cx, |chat, cx| {
                    chat.chat_context
                        .input
                        .update(cx, |input, cx| input.set_value(text, window, cx));
                });
            });
        };

        edit("x".repeat(MAX_INSTRUCTIONS_BYTES + 1), &mut window_cx);
        window_cx.update(|_, cx| assert!(view.read(cx).chat_context_too_long(cx).is_some()));

        edit("Edited".to_owned(), &mut window_cx);
        let id = window_cx.update(|_, cx| {
            let chat = view.read(cx);
            let unsaved = chat.unsaved_chat_context(cx);

            assert!(chat.chat_context_too_long(cx).is_none());
            assert_eq!(
                unsaved.as_ref().map(|(_, text)| text.as_str()),
                Some("Edited")
            );

            unsaved.expect("an edit").0
        });

        window_cx.update(|_, cx| view.update(cx, |chat, _| chat.forget_chat_context(id)));
        window_cx.update(|_, cx| {
            assert!(
                view.read(cx).unsaved_chat_context(cx).is_none(),
                "a deleted conversation's edit is not saved at quit"
            );
        });
    }

    #[gpui::test]
    fn reopening_context_keeps_an_edit_that_could_not_be_saved(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| fixture(window, cx))
            })
            .expect("open chat context fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let long = "x".repeat(MAX_INSTRUCTIONS_BYTES + 1);

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.open_context(window, cx);
                chat.chat_context
                    .input
                    .update(cx, |input, cx| input.set_value(long.clone(), window, cx));
                chat.save_chat_context(cx);
                chat.back_to_conversation(window, cx);
                chat.open_context(window, cx);
            });
        });

        window_cx.update(|_, cx| {
            let chat = view.read(cx);

            assert!(chat.error.is_some(), "the refused save is reported");
            assert_eq!(chat.chat_context.input.read(cx).value().as_ref(), long);
        });

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.chat_context
                    .input
                    .update(cx, |input, cx| input.set_value("Shorter", window, cx));
                chat.save_chat_context(cx);
            });
        });
        window_cx.update(|_, cx| {
            assert!(
                view.read(cx).error.is_none(),
                "the limit warning clears once it fits"
            );
        });
    }

    #[gpui::test]
    fn another_conversations_context_keeps_a_refused_edit(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| fixture(window, cx))
            })
            .expect("open chat context fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let long = "x".repeat(MAX_INSTRUCTIONS_BYTES + 1);
        let first =
            window_cx.update(|_, cx| view.read(cx).snapshot.clone().expect("a conversation"));
        let first_id = first.id;
        let second = halfstep_core::SessionSnapshot {
            id: serde_json::from_str("\"00000000-0000-4000-8000-0000000000b2\"")
                .expect("a conversation id"),
            ..first.clone()
        };

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.open_context(window, cx);
                chat.chat_context
                    .input
                    .update(cx, |input, cx| input.set_value(long.clone(), window, cx));
                chat.save_chat_context(cx);
                chat.snapshot = Some(second);
                chat.open_context(window, cx);
            });
        });
        window_cx.update(|_, cx| {
            let chat = view.read(cx);

            assert_eq!(chat.chat_context.input.read(cx).value().as_ref(), "");
            assert!(
                chat.chat_context_too_long(cx).is_some(),
                "Quit still sees the refused edit"
            );
        });

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.snapshot = Some(first);
                chat.open_context(window, cx);
            });
        });
        window_cx.update(|_, cx| {
            assert_eq!(
                view.read(cx).chat_context.input.read(cx).value().as_ref(),
                long
            );
        });

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.handle_event(halfstep_core::EngineEvent::SessionDeleted(first_id), cx);
            });
        });
        window_cx.update(|_, cx| {
            let chat = view.read(cx);

            assert!(chat.chat_context_too_long(cx).is_none());
            assert!(chat.unsaved_context_sessions(cx).is_empty());
        });
    }

    #[gpui::test]
    fn new_conversation_leaves_a_conversation_with_chat_context(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut view = fixture(window, cx);
                    if let Some(session) = &mut view.snapshot {
                        session.messages.clear();
                        session.pending.clear();
                    }

                    view
                })
            })
            .expect("open chat context fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        window_cx.update(|_, cx| assert!(view.read(cx).open_conversation_is_new(cx)));

        window_cx.update(|_, cx| {
            view.update(cx, |chat, _| {
                if let Some(session) = &mut chat.snapshot {
                    session.chat_context = Some("Postgres migration notes".to_owned());
                }
            });
        });
        window_cx.update(|_, cx| {
            assert!(
                !view.read(cx).open_conversation_is_new(cx),
                "saved chat context makes it written in"
            );
        });
    }
}
