//! A suggested next message, shown as ghost text in the empty composer.
//!
//! Tab fills the composer without sending. Typing hides the suggestion, and
//! Escape, sending, or a new reply clears it.
//! Nothing is stored, and opening a saved conversation never asks for one.

use std::time::Duration;

use gpui_kit::component::ActiveTheme;
use gpui_kit::{
    Animation, AnimationExt, AnyElement, Context, ElementId, SharedString, Task, Window, div,
    prelude::*, px,
};
use halfstep_core::{
    BackendError, ChatRequest, MessageId, Provider, SessionSnapshot, next_message_request,
    read_suggestion, suggestion_anchor, suggestion_origin,
};
use halfstep_providers::Connections;
use tokio::runtime::Handle;

use super::{ChatView, Screen};
use crate::{appearance::UiMetrics, composer_keys::HintItem, settings::SuggestionModel, ui_kit};

/// The composer's placeholder while no suggestion shows.
pub(super) const PLACEHOLDER: &str = "Ask anything…";

/// Ghost text fades in over this long, so it does not pop in while the user reads.
const FADE_IN: Duration = Duration::from_millis(150);

/// Ghost text is the placeholder's color at this opacity: clearly fainter than the
/// placeholder, which it replaces, and than anything typed.
const GHOST_OPACITY: f32 = 0.55;

/// With Increase Contrast on, ghost text stays nearer the placeholder.
const GHOST_OPACITY_HIGH_CONTRAST: f32 = 0.8;

/// The ghost text never grows the composer; longer suggestions end in an ellipsis.
const MAX_LINES: usize = 3;

/// The key hint item shown while a suggestion can be accepted.
pub(super) const ACCEPT_HINT: HintItem = HintItem {
    keystroke: "tab",
    label: "accept",
};

/// Where suggestions come from: the user's connections, on Halfstep's Tokio runtime.
pub(super) struct Source {
    pub connections: Connections,
    pub runtime: Handle,
}

/// The suggestion for the conversation's last finished reply.
pub(super) struct Suggestions {
    enabled: bool,
    model: SuggestionModel,
    /// `None` in tests, which supply results with [`ChatView::suggestion_arrived`].
    source: Option<Source>,
    target: Option<Target>,
    /// Whether the editor's placeholder is cleared for ghost text.
    ghosting: bool,
}

struct Target {
    anchor: MessageId,
    provider: Provider,
    state: TargetState,
}

enum TargetState {
    /// The reply finished while Halfstep was open; ask once the composer is free.
    Wanted,
    Loading {
        _request: Task<()>,
        _abort: AbortOnDrop,
    },
    Ready(SharedString),
    /// Dismissed, accepted, empty, or failed; nothing more for this reply.
    Done,
}

impl Suggestions {
    pub(super) fn new(enabled: bool, model: SuggestionModel, source: Option<Source>) -> Self {
        Self {
            enabled,
            model,
            source,
            target: None,
            ghosting: false,
        }
    }

    pub(super) fn cancel_pending(&mut self, provider: Provider) {
        if let Some(target) = &self.target
            && target.provider == provider
            && matches!(
                target.state,
                TargetState::Wanted | TargetState::Loading { .. }
            )
        {
            self.target = None;
        }
    }

    fn ready_text(&self) -> Option<&SharedString> {
        match &self.target {
            Some(Target {
                state: TargetState::Ready(text),
                ..
            }) => Some(text),
            _ => None,
        }
    }
}

impl ChatView {
    pub(crate) fn set_suggestions(
        &mut self,
        enabled: bool,
        model: SuggestionModel,
        cx: &mut Context<Self>,
    ) {
        self.suggestions.enabled = enabled;
        self.suggestions.model = model;
        if !enabled {
            self.suggestions.target = None;
        }
        cx.notify();
    }

    pub(super) fn offer_suggestion(
        &mut self,
        previous_reply: Option<MessageId>,
        after: &SessionSnapshot,
    ) {
        let Some((anchor, provider)) = suggestion_origin(after) else {
            return;
        };

        if self.suggestions.enabled
            && previous_reply != Some(anchor)
            && self.model_choices.is_enabled(provider)
        {
            self.suggestions.target = Some(Target {
                anchor,
                provider,
                state: TargetState::Wanted,
            });
        }
    }

    /// Brings the suggestion in line with the conversation and composer: forgets one
    /// for an older reply, asks for a wanted one once the composer is free, and shows
    /// or hides the placeholder under the ghost text.
    ///
    /// Runs while drawing, so nothing is asked for while the panel is collapsed or
    /// another screen shows.
    pub(super) fn sync_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let anchor = self.snapshot.as_ref().and_then(suggestion_anchor);
        if self
            .suggestions
            .target
            .as_ref()
            .is_some_and(|target| Some(target.anchor) != anchor)
        {
            self.suggestions.target = None;
        }

        let wanted = matches!(
            self.suggestions.target,
            Some(Target {
                state: TargetState::Wanted,
                ..
            })
        );
        if wanted && self.composer_is_free(cx) {
            self.request_suggestion(cx);
        }

        let ghosting = self.visible_suggestion(cx).is_some();
        if ghosting != self.suggestions.ghosting {
            self.suggestions.ghosting = ghosting;
            let placeholder = if ghosting { "" } else { PLACEHOLDER };
            self.input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
    }

    /// Whether the composer could take a suggestion: empty, on the conversation,
    /// and not busy with dictation or a queued edit.
    fn composer_is_free(&self, cx: &Context<Self>) -> bool {
        matches!(self.screen, Screen::Conversation)
            && self.input.read(cx).text().len() == 0
            && self.pending_images.is_empty()
            && self.pending_texts.is_empty()
            && self.queued_edit.is_none()
            && !self.dictation.state.read(cx).status().is_active()
    }

    /// The suggestion to draw as ghost text: ready, with the composer free and the
    /// reply fully revealed, so it never competes with text still arriving.
    pub(super) fn visible_suggestion(&self, cx: &Context<Self>) -> Option<SharedString> {
        let text = self.suggestions.ready_text()?;
        let revealing = self.message_views.iter().any(|view| view.revealing);

        (self.composer_is_free(cx) && !revealing).then(|| text.clone())
    }

    /// The suggestion request for the conversation's finished reply. It goes to
    /// the model, connection, and account of that reply, never to what the picker
    /// now shows; the fast setting only picks the lighter model there.
    fn suggestion_request(&self) -> Option<ChatRequest> {
        let session = self.snapshot.as_ref()?;

        next_message_request(session, &self.instructions)
    }

    fn request_suggestion(&mut self, cx: &mut Context<Self>) {
        let request = self.suggestion_request();
        let Some(target) = self.suggestions.target.as_mut() else {
            return;
        };
        let anchor = target.anchor;
        let (Some(source), Some(request)) = (&self.suggestions.source, request) else {
            target.state = TargetState::Done;

            return;
        };

        let connections = source.connections.clone();
        let fast = self.suggestions.model == SuggestionModel::Fast;
        let work = source.runtime.spawn(async move {
            let stream = if fast {
                connections.stream_fast_suggestion(request).await?
            } else {
                connections.stream_suggestion(request).await?
            };

            read_suggestion(stream).await
        });
        let abort = AbortOnDrop(work.abort_handle());
        let task = cx.spawn(async move |view, cx| {
            let result = work.await.unwrap_or(Ok(None));
            let _ = view.update(cx, |this, cx| this.suggestion_arrived(anchor, result, cx));
        });
        target.state = TargetState::Loading {
            _request: task,
            _abort: abort,
        };
    }

    /// Takes a finished request for `anchor`; a result for an older reply is dropped.
    pub(super) fn suggestion_arrived(
        &mut self,
        anchor: MessageId,
        result: Result<Option<String>, BackendError>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self
            .suggestions
            .target
            .as_mut()
            .filter(|target| target.anchor == anchor)
        else {
            return;
        };

        // A failed suggestion is not worth an error in the composer.
        target.state = match result {
            Ok(Some(text)) => TargetState::Ready(text.into()),
            Ok(None) | Err(_) => TargetState::Done,
        };
        cx.notify();
    }

    /// Fills the composer with the suggestion without sending it.
    pub(super) fn accept_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.visible_suggestion(cx) else {
            cx.propagate();

            return;
        };

        self.finish_suggestion();
        self.set_composer_text(&text, window, cx);
        cx.notify();
    }

    pub(super) fn dismiss_suggestion(&mut self, cx: &mut Context<Self>) {
        if self.visible_suggestion(cx).is_none() {
            cx.propagate();

            return;
        }

        self.finish_suggestion();
        cx.notify();
    }

    fn finish_suggestion(&mut self) {
        if let Some(target) = self.suggestions.target.as_mut() {
            target.state = TargetState::Done;
        }
    }

    /// Prepends the Tab-accept hint ahead of the send keys while a suggestion shows.
    pub(super) fn push_accept_hint(items: &mut Vec<HintItem>) {
        items.insert(0, ACCEPT_HINT);
    }

    /// The ghost text, laid over the editor where its placeholder would be, fainter
    /// than the placeholder and in the editor's type. It never takes clicks.
    pub(super) fn render_suggestion_text(
        &self,
        text: SharedString,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let anchor = self.suggestions.target.as_ref()?.anchor;
        let metrics = UiMetrics::read(cx);
        let size = metrics.control_size();
        // Dimmer than the placeholder, so a suggestion never reads as typed text.
        // Increase Contrast keeps it closer to the placeholder.
        let dim = if metrics.increase_contrast {
            GHOST_OPACITY_HIGH_CONTRAST
        } else {
            GHOST_OPACITY
        };

        Some(
            div()
                .debug_selector(|| "composer-suggestion".to_owned())
                .absolute()
                .top(size.input_py())
                .left(size.input_px())
                .right(size.input_px())
                // The composer sets its editor in the transcript's type.
                .text_size(px(metrics.body_font_size))
                .line_height(px(metrics.body_line_height))
                .line_clamp(MAX_LINES)
                .text_color(cx.theme().muted_foreground.opacity(dim))
                .child(text)
                .with_animation(
                    // Keyed by reply, so each new suggestion fades in once.
                    ElementId::Name(format!("composer-suggestion-{anchor}").into()),
                    Animation::new(FADE_IN).with_easing(ui_kit::ease_out()),
                    |element, delta| element.opacity(delta),
                )
                .into_any_element(),
        )
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_view::alignment_tests::fixture_with;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_kit::{px, size};

    /// A conversation whose last reply finished in a completed run.
    fn finished_conversation() -> SessionSnapshot {
        crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Suggestion fixture",
            "messages": [
                {
                    "id": "00000000-0000-0000-0000-000000000002",
                    "role": "User",
                    "content": "Add a button.",
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": null
                },
                {
                    "id": "00000000-0000-0000-0000-000000000003",
                    "role": "Assistant",
                    "content": "Done.",
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": "00000000-0000-0000-0000-000000000004"
                }
            ],
            "runs": [{
                "id": "00000000-0000-0000-0000-000000000004",
                "input_id": "00000000-0000-0000-0000-000000000002",
                "assistant_id": "00000000-0000-0000-0000-000000000003",
                "selection": { "provider": "ChatGpt", "model": "gpt-6.1-sol", "account_id": null },
                "status": "Complete",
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

    fn open(cx: &mut TestAppContext) -> (VisualTestContext, gpui_kit::Entity<ChatView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
            cx.bind_keys(crate::composer_bindings());
        });
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(520.), px(900.))), |window, cx| {
                let mut view = fixture_with(finished_conversation(), window, cx);
                view.suggestions = Suggestions::new(true, SuggestionModel::Fast, None);
                view
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        draw(&mut window_cx);

        (window_cx, view)
    }

    fn draw(window_cx: &mut VisualTestContext) {
        for _ in 0..2 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    /// Offers a suggestion for the fixture's last reply and delivers `text` for it.
    fn suggest(window_cx: &mut VisualTestContext, view: &gpui_kit::Entity<ChatView>, text: &str) {
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let session = chat.snapshot.clone().expect("fixture conversation");
                chat.offer_suggestion(None, &session);
                let anchor = chat
                    .suggestions
                    .target
                    .as_ref()
                    .expect("a finished reply is offered")
                    .anchor;
                chat.suggestion_arrived(anchor, Ok(Some(text.to_owned())), cx);
            })
        });
        draw(window_cx);
    }

    fn composer(window_cx: &mut VisualTestContext, view: &gpui_kit::Entity<ChatView>) -> String {
        window_cx.update(|_, cx| view.read(cx).input.read(cx).value().to_string())
    }

    fn shows(window_cx: &mut VisualTestContext) -> bool {
        window_cx.debug_bounds("composer-suggestion").is_some()
    }

    fn focus_composer(window_cx: &mut VisualTestContext, view: &gpui_kit::Entity<ChatView>) {
        window_cx.update(|window, cx| view.update(cx, |chat, cx| chat.focus_input(window, cx)));
        draw(window_cx);
    }

    #[gpui::test]
    fn tab_fills_the_composer_without_sending(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        suggest(&mut window_cx, &view, "Can you also add a test?");
        focus_composer(&mut window_cx, &view);
        assert!(shows(&mut window_cx));

        window_cx.simulate_keystrokes("tab");
        draw(&mut window_cx);

        assert_eq!(composer(&mut window_cx, &view), "Can you also add a test?");
        assert!(!shows(&mut window_cx));
        let session = window_cx.update(|_, cx| view.read(cx).snapshot.clone().unwrap());
        assert!(session.pending.is_empty(), "nothing was sent");
    }

    #[gpui::test]
    fn typing_hides_it_and_clearing_brings_it_back(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        suggest(&mut window_cx, &view, "Thanks, that works");
        focus_composer(&mut window_cx, &view);

        window_cx.simulate_input("Wh");
        draw(&mut window_cx);
        assert!(!shows(&mut window_cx));

        window_cx.simulate_keystrokes("backspace backspace");
        draw(&mut window_cx);
        assert!(shows(&mut window_cx));
    }

    #[gpui::test]
    fn escape_dismisses_it_for_this_reply(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        suggest(&mut window_cx, &view, "Thanks, that works");
        focus_composer(&mut window_cx, &view);

        window_cx.simulate_keystrokes("escape");
        draw(&mut window_cx);
        assert!(!shows(&mut window_cx));

        window_cx.simulate_input("x");
        window_cx.simulate_keystrokes("backspace");
        draw(&mut window_cx);
        assert!(!shows(&mut window_cx), "a dismissed suggestion stays gone");
    }

    #[gpui::test]
    fn escape_collapses_the_panel_only_once_the_suggestion_is_gone(cx: &mut TestAppContext) {
        let collapsed = std::rc::Rc::new(std::cell::Cell::new(0));
        let (mut window_cx, view) = open(cx);
        let counter = collapsed.clone();
        window_cx.update(|_, cx| {
            cx.on_action(move |_: &crate::Hide, _| counter.set(counter.get() + 1));
        });
        suggest(&mut window_cx, &view, "Thanks, that works");
        focus_composer(&mut window_cx, &view);

        window_cx.simulate_keystrokes("escape");
        draw(&mut window_cx);

        assert_eq!(
            collapsed.get(),
            0,
            "the first Escape dismisses the suggestion"
        );

        window_cx.simulate_keystrokes("escape");
        draw(&mut window_cx);

        assert_eq!(collapsed.get(), 1);
    }

    #[gpui::test]
    fn without_a_suggestion_tab_stays_with_the_editor(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        focus_composer(&mut window_cx, &view);

        window_cx.simulate_keystrokes("tab");
        draw(&mut window_cx);

        assert_eq!(composer(&mut window_cx, &view), "  ", "the editor indented");
    }

    #[gpui::test]
    fn a_result_for_an_older_reply_is_dropped(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let session = chat.snapshot.clone().unwrap();
                chat.offer_suggestion(None, &session);
                let older = serde_json::from_value(serde_json::json!(
                    "00000000-0000-0000-0000-000000000002"
                ))
                .unwrap();
                chat.suggestion_arrived(older, Ok(Some("stale".into())), cx);
            })
        });
        draw(&mut window_cx);

        assert!(!shows(&mut window_cx));
    }

    #[gpui::test]
    fn saved_conversations_and_unchanged_replies_ask_for_nothing(cx: &mut TestAppContext) {
        use halfstep_core::{EngineEvent, PendingInput};

        let (mut window_cx, view) = open(cx);

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let session = chat.snapshot.clone().unwrap();
                chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
                assert!(chat.suggestions.target.is_none(), "same reply as before");

                let mut blocked = session.clone();
                let mut queued = blocked.messages[0].clone();
                queued.id = serde_json::from_value(serde_json::json!(
                    "00000000-0000-0000-0000-000000000005"
                ))
                .unwrap();
                blocked.pending.push(PendingInput {
                    message_id: queued.id,
                    selection: blocked.runs[0].selection.clone(),
                });
                blocked.messages.push(queued);
                blocked.paused = true;
                chat.handle_event(EngineEvent::SessionChanged(blocked), cx);
                chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
                assert!(
                    chat.suggestions.target.is_none(),
                    "withdrawing a queued input"
                );

                chat.suggestions.enabled = false;
                chat.offer_suggestion(None, &session);
                assert!(chat.suggestions.target.is_none(), "turned off");
            })
        });
    }

    #[gpui::test]
    fn nothing_is_asked_while_the_composer_holds_a_draft(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        focus_composer(&mut window_cx, &view);
        window_cx.simulate_input("draft");
        let wanted = |window_cx: &mut VisualTestContext| {
            window_cx.update(|_, cx| {
                matches!(
                    view.read(cx).suggestions.target,
                    Some(Target {
                        state: TargetState::Wanted,
                        ..
                    })
                )
            })
        };

        window_cx.update(|_, cx| {
            view.update(cx, |chat, _| {
                let session = chat.snapshot.clone().unwrap();
                chat.offer_suggestion(None, &session);
            })
        });
        draw(&mut window_cx);
        assert!(wanted(&mut window_cx), "waits while a draft is typed");

        window_cx.simulate_keystrokes("cmd-a backspace");
        draw(&mut window_cx);
        assert!(!wanted(&mut window_cx), "asks once the composer is empty");
    }

    #[gpui::test]
    fn a_connection_change_discards_only_its_own_pending_suggestion(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        let mut session = finished_conversation();
        session.runs[0].selection.provider = Provider::Gemini;
        let anchor = suggestion_anchor(&session).expect("finished reply");

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.snapshot = Some(session.clone());
                chat.offer_suggestion(None, &session);

                let (reply, _receiver) = async_channel::bounded(1);
                chat.pause_for_connection_change(Provider::OpenAi, reply, cx);
                chat.suggestion_arrived(anchor, Ok(Some("Keep this".into())), cx);
                assert_eq!(chat.visible_suggestion(cx).as_deref(), Some("Keep this"));

                chat.offer_suggestion(None, &session);
                let (reply, _receiver) = async_channel::bounded(1);
                chat.pause_for_connection_change(Provider::Gemini, reply, cx);
                chat.suggestion_arrived(anchor, Ok(Some("Too late".into())), cx);
                assert!(chat.visible_suggestion(cx).is_none());

                chat.offer_suggestion(None, &session);
                let mut choices = chat.model_choices.clone();
                choices.set_enabled(Provider::Gemini, false);
                chat.set_model_choices(choices, cx);
                assert!(chat.suggestions.target.is_none(), "canceled while waiting");

                chat.offer_suggestion(None, &session);
                chat.set_model_choices(Default::default(), cx);
                assert!(chat.suggestions.target.is_none(), "no offer while disabled");
            })
        });
    }

    #[gpui::test]
    fn the_request_stays_with_the_reply_when_the_picker_changes(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        focus_composer(&mut window_cx, &view);
        window_cx.simulate_input("draft");
        let reply = halfstep_core::ModelSelection {
            provider: halfstep_core::Provider::ChatGpt,
            model: "gpt-6.1-sol".to_owned(),
            display_name: None,
            account_id: Some("reply-account".to_owned()),
        };

        window_cx.update(|_, cx| {
            view.update(cx, |chat, _| {
                let mut session = chat.snapshot.clone().expect("fixture conversation");
                session.runs[0].selection = reply.clone();
                chat.snapshot = Some(session.clone());
                chat.offer_suggestion(None, &session);
                // Picked while the draft holds the suggestion back.
                chat.selection = Some(halfstep_core::ModelSelection {
                    provider: halfstep_core::Provider::Anthropic,
                    model: "claude-opus-5-5".to_owned(),
                    display_name: None,
                    account_id: None,
                });
            })
        });
        window_cx.simulate_keystrokes("cmd-a backspace");
        draw(&mut window_cx);

        let request = |window_cx: &mut VisualTestContext, model| {
            window_cx.update(|_, cx| {
                view.update(cx, |chat, _| {
                    chat.suggestions.model = model;
                    chat.suggestion_request().expect("a finished reply")
                })
            })
        };
        let fast = request(&mut window_cx, SuggestionModel::Fast);
        assert_eq!(fast.selection.provider, halfstep_core::Provider::ChatGpt);
        assert_eq!(fast.selection.account_id, reply.account_id);
        assert_eq!(
            fast.selection.model, reply.model,
            "the provider chooses an available sibling when sending"
        );
        let chat = request(&mut window_cx, SuggestionModel::Chat);
        assert_eq!(chat.selection, reply, "the reply's own model");
    }

    #[gpui::test]
    fn the_ghost_text_starts_where_typed_text_does(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx);
        suggest(&mut window_cx, &view, "Where does this start?");
        let size = UiMetrics::default().control_size();

        let editor = window_cx
            .debug_bounds("composer-input")
            .expect("editor rendered");
        let ghost = window_cx
            .debug_bounds("composer-suggestion")
            .expect("suggestion rendered");

        assert!((ghost.left() - (editor.left() + size.input_px())).abs() < px(0.5));
        assert!((ghost.top() - (editor.top() + size.input_py())).abs() < px(0.5));
        assert!(ghost.right() <= editor.right() - size.input_px() + px(0.5));
        let placeholder = window_cx.update(|_, cx| {
            view.read(cx)
                .input
                .read(cx)
                .presentation()
                .placeholder()
                .clone()
        });
        assert_eq!(placeholder.as_ref(), "", "the placeholder makes way");
    }
}
