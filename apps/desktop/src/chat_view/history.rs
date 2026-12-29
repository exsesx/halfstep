//! The Conversations screen: a searchable Kit command list, grouped by the day each
//! conversation was last active. A row opens its conversation; its context menu
//! renames it, regenerates its title, or deletes it. The menu opens on a right click,
//! and on Shift-F10 for the highlighted row, which is scrolled into view first.

use std::rc::Rc;

use gpui_kit::base::actions::{Confirm, SelectDown, SelectUp};
use gpui_kit::component::{
    ActiveTheme, Icon, IndexPath, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    command::{Command, CommandGroup, CommandItem, CommandState},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, PopupMenuItem, ShowContextMenu},
    v_flex,
};
use gpui_kit::{
    AnyElement, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Styled,
    Window, assets, div, prelude::*,
};
use halfstep_core::{ChatError, SessionId, SessionSnapshot, SessionSummary};
use halfstep_macos::LocalTime;

use super::{ChatView, Screen, now_ms, timestamps};
use crate::{appearance::UiMetrics, ui_kit};

/// The title a conversation has until its first message names it.
pub(super) const UNTITLED: &str = halfstep_core::DEFAULT_TITLE;

/// One day's conversations, most recent first.
pub(super) struct DayGroup<'a> {
    pub label: String,
    pub sessions: Vec<&'a SessionSummary>,
}

/// Groups `sessions`, already newest first, under day labels. Conversations never
/// written in (no messages and no chat context) are left out, except those in `kept`
/// (the open one, and any with a Context edit not yet saved, so it can be reached), so
/// new chats do not pile up. A written-in conversation always shows, even one renamed
/// to the placeholder.
pub(super) fn day_groups<'a>(
    sessions: impl IntoIterator<Item = &'a SessionSummary>,
    kept: &[SessionId],
    now: LocalTime,
) -> Vec<DayGroup<'a>> {
    let mut groups: Vec<DayGroup<'a>> = Vec::new();

    for session in sessions {
        let untouched = session.message_count == 0 && !session.has_chat_context;
        if untouched && !kept.contains(&session.id) {
            continue;
        }

        let label = timestamps::day_label(halfstep_macos::local_time(session.updated_at_ms), now);
        match groups.last_mut() {
            Some(group) if group.label == label => group.sessions.push(session),
            _ => groups.push(DayGroup {
                label,
                sessions: vec![session],
            }),
        }
    }

    groups
}

/// The conversations whose title contains `query`, ignoring case and the
/// query's surrounding spaces; an empty query keeps them all.
pub(super) fn matching<'a>(
    sessions: &'a [SessionSummary],
    query: &str,
) -> impl Iterator<Item = &'a SessionSummary> {
    let query = query.trim().to_lowercase();

    sessions
        .iter()
        .filter(move |session| session.title.to_lowercase().contains(&query))
}

/// The conversation at `index` of the list, whose sections are the day groups.
fn row_id(rows: &[Vec<SessionId>], index: IndexPath) -> Option<SessionId> {
    rows.get(index.section)?.get(index.row).copied()
}

impl ChatView {
    /// Shows the list with an empty search, ready for typing, and no row
    /// highlighted until the pointer or the arrow keys pick one.
    pub(super) fn show_history(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        self.leave_queued_edit(window, cx);
        self.stop_dictation(cx);
        self.screen = Screen::History;
        self.history
            .query
            .update(cx, |query, cx| query.set_value("", window, cx));
        self.history.search.update(cx, |search, cx| {
            search.set_query("", window, cx);
            search.set_selected_index(None, window, cx);
        });
        window.focus(&self.history.query.focus_handle(cx), cx);
        cx.notify();
    }

    /// Up and Down from the search field move into the list; Return opens the
    /// highlighted row, or the first one.
    fn search_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        if !matches!(key, "up" | "down" | "enter") || event.keystroke.modifiers.modified() {
            return;
        }
        cx.stop_propagation();

        let list = self.history.search.clone();
        let highlighted = list.read(cx).selected_index().is_some();
        list.update(cx, |list, cx| list.focus(window, cx));
        match key {
            "up" => window.dispatch_action(Box::new(SelectUp), cx),
            "down" => window.dispatch_action(Box::new(SelectDown), cx),
            _ => {
                if !highlighted {
                    window.dispatch_action(Box::new(SelectDown), cx);
                }
                window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
            }
        }
    }

    /// Asks for a new name in a dialog, starting from the current one. Closing the
    /// dialog returns focus to whatever held it when this ran, so the row menu calls
    /// this once it has closed and handed focus back.
    fn start_rename(
        &mut self,
        id: SessionId,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.history.renaming = Some(id);
        self.history
            .rename_input
            .update(cx, |input, cx| input.set_value(title, window, cx));
        let input = self.history.rename_input.clone();
        let owner = cx.weak_entity();
        window.open_dialog(cx, move |dialog, window, cx| {
            let metrics = UiMetrics::read(cx);
            let owner = owner.clone();
            let ring =
                ui_kit::keyboard_focused("rename-focus", &input.focus_handle(cx), window, cx);

            dialog
                .title("Rename conversation")
                .w(metrics.text(360.))
                .child(
                    Input::new(&input)
                        .with_size(metrics.control_size())
                        .focus_bordered(ring)
                        .accessibility_id("history.rename"),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("cancel-rename")
                                    .outline()
                                    .with_size(metrics.control_size())
                                    .label("Cancel"),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("confirm-rename")
                                    .primary()
                                    .with_size(metrics.control_size())
                                    .label("Rename"),
                            ),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let _ = owner.update(cx, |this, cx| this.finish_rename(cx));

                    true
                })
        });
        // Once, not in the builder: Kit rebuilds the dialog every frame, and focusing
        // there would pull Tab focus back from the buttons.
        let input = self.history.rename_input.focus_handle(cx);
        window.focus(&input, cx);
    }

    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let (Some(id), Some(engine)) = (self.history.renaming.take(), self.engine.clone()) else {
            return;
        };
        let title = self.history.rename_input.read(cx).value().to_string();
        cx.spawn(async move |view, cx| {
            let result = engine.rename_session(id, title).await;
            let sessions = engine.list_sessions().await;
            let _ = view.update(cx, |this, cx| {
                this.apply_title_change(id, result, sessions, cx);
            });
        })
        .detach();
    }

    fn apply_title_change(
        &mut self,
        id: SessionId,
        result: Result<SessionSnapshot, ChatError>,
        sessions: Result<Vec<SessionSummary>, ChatError>,
        cx: &mut Context<Self>,
    ) {
        match (result, sessions) {
            (Ok(snapshot), Ok(sessions)) => {
                self.sessions = sessions;
                if self.snapshot.as_ref().is_some_and(|open| open.id == id) {
                    self.apply_snapshot(snapshot, cx);
                }
            }
            (Err(error), _) | (_, Err(error)) => self.error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// Asks before deleting `target`, with Cancel focused so Return keeps the
    /// conversation.
    fn confirm_delete(
        &mut self,
        target: SessionSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.screen = Screen::ConfirmDelete(target);
        window.focus(&self.history.cancel_delete, cx);
        cx.notify();
    }

    /// Returns from the delete confirmation to the list as it was, with the keyboard
    /// in the search field.
    pub(super) fn return_to_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = Screen::History;
        window.focus(&self.history.query.focus_handle(cx), cx);
        cx.notify();
    }

    /// Returns to the list once the conversation is deleted. The keyboard goes back
    /// to the search field only from the confirmation's own buttons, so another view
    /// that took focus meanwhile keeps it.
    pub(super) fn finish_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let history = &self.history;
        if history.cancel_delete.is_focused(window) || history.confirm_delete.is_focused(window) {
            self.return_to_history(window, cx);
        } else {
            self.screen = Screen::History;
            cx.notify();
        }
    }

    /// Asks for the menu of the highlighted row, `id` at `index`, which the next
    /// frame opens. Kit opens a row's menu only where the row is drawn, and scrolls
    /// to the highlight only when it changes, so setting it again brings a row that
    /// was scrolled away back into that frame.
    fn request_row_menu(
        &mut self,
        id: SessionId,
        index: IndexPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.history.menu_request = Some(id);
        self.history.search.update(cx, |list, cx| {
            list.set_selected_index(None, window, cx);
            list.set_selected_index(Some(index), window, cx);
        });
        cx.notify();
    }

    fn regenerate_title(&mut self, id: SessionId, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        self.history.retitling = Some(id);
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = engine.regenerate_title(id).await;
            let sessions = engine.list_sessions().await;
            let _ = view.update(cx, |this, cx| {
                this.history.retitling = None;
                this.apply_title_change(id, result, sessions, cx);
            });
        })
        .detach();
    }

    /// Draws the list. `menu_request` is the row whose menu was asked for since the
    /// last frame: that row carries a focus target for this frame only, and the menu
    /// action is sent to it once the frame is drawn, so a row that is not in the
    /// frame opens nothing.
    pub(super) fn render_history(
        &self,
        menu_request: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let search_ring = ui_kit::keyboard_focused(
            "history-search-focus",
            &self.history.query.focus_handle(cx),
            window,
            cx,
        );
        let now = halfstep_macos::local_time(now_ms());
        let current = self.snapshot.as_ref().map(|session| session.id);
        let kept: Vec<SessionId> = current
            .into_iter()
            .chain(self.unsaved_context_sessions(cx))
            .collect();
        let query = self.history.query.read(cx).value();
        let groups = day_groups(matching(&self.sessions, &query), &kept, now);
        let rows: Rc<[Vec<SessionId>]> = groups
            .iter()
            .map(|group| group.sessions.iter().map(|session| session.id).collect())
            .collect();

        let menu_target = menu_request.map(|id| (id, cx.focus_handle()));
        if let Some((_, target)) = menu_target.clone() {
            window.defer(cx, move |window, cx| {
                target.dispatch_action(&ShowContextMenu, window, cx)
            });
        }

        let view = cx.weak_entity();
        let busy = self.busy;
        let clock_24h = self.clock_24h;
        let muted = cx.theme().muted_foreground;

        // The list's own search field is a bare line; this one is framed like
        // every other field, and filters the list as it changes.
        let mut command = Command::new(&self.history.search)
            .searchable(false)
            .bordered(false)
            .accessibility_id("history.list")
            .max_h(gpui_kit::relative(1.))
            .flex_1()
            .min_h_0()
            .bg(gpui_kit::transparent_black())
            .on_confirm({
                let view = view.clone();
                let rows = rows.clone();
                move |index: IndexPath, window, cx| {
                    let Some(id) = row_id(&rows, index) else {
                        return;
                    };

                    let _ = view.update(cx, |this, cx| this.select_conversation(id, window, cx));
                }
            })
            .empty(move |_, _, _| {
                div()
                    .py(metrics.spacing(24.))
                    .w_full()
                    .text_center()
                    .text_sm()
                    .text_color(muted)
                    .child("No conversations match")
            })
            .footer(move |_, _, cx| {
                v_flex()
                    .px(metrics.spacing(12.))
                    .pt(metrics.spacing(10.))
                    .gap(metrics.spacing(4.))
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        h_flex()
                            .gap(metrics.spacing(4.))
                            .child(ui_kit::key_hint("enter", cx))
                            .child("open ·")
                            .child(ui_kit::key_hint("shift-f10", cx))
                            .child("or right-click for more"),
                    )
                    .child("Stored locally. Conversations never expire automatically.")
            });

        for group in &groups {
            let items = group.sessions.iter().map(|session| {
                let session = (*session).clone();
                let id = session.id;
                let menu_target = menu_target
                    .as_ref()
                    .filter(|(requested, _)| *requested == id)
                    .map(|(_, target)| target.clone());
                let open = current == Some(id);
                let retitling = self.history.retitling == Some(id);
                let time = timestamps::clock_time(
                    halfstep_macos::local_time(session.updated_at_ms),
                    clock_24h,
                );
                let paused = session.paused && session.pending_count > 0;
                let view = view.clone();

                CommandItem::new()
                    .label(session.title.clone())
                    .child(move |_, cx| {
                        let view = view.clone();
                        let target = session.clone();

                        h_flex()
                            .id(gpui_kit::ElementId::Name(
                                format!("conversation-row-{id}").into(),
                            ))
                            .debug_selector(move || format!("conversation-row-{id}"))
                            .flex_1()
                            .min_w_0()
                            .gap(metrics.spacing(8.))
                            .pr(metrics.spacing(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .when(retitling, |title| {
                                        title.text_color(cx.theme().muted_foreground)
                                    })
                                    .child(session.title.clone()),
                            )
                            .when(paused, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("Paused"),
                                )
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(time.clone()),
                            )
                            // The open conversation is checked; every row keeps the
                            // check's room, so the times line up.
                            .child(div().flex_none().size(metrics.spacing(14.)).when(
                                open,
                                |slot| {
                                    slot.child(
                                        Icon::new(assets::IconName::Check)
                                            .size(metrics.spacing(14.))
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                },
                            ))
                            .when_some(menu_target.as_ref(), |row, menu_target| {
                                row.child(div().absolute().track_focus(menu_target))
                            })
                            .context_menu(move |menu, _, _| {
                                let rename = view.clone();
                                let regenerate = view.clone();
                                let delete = view.clone();
                                let target = target.clone();
                                let title = target.title.clone();

                                menu.item(PopupMenuItem::new("Rename…").disabled(busy).on_click(
                                    move |_, window, cx| {
                                        let rename = rename.clone();
                                        let title = title.clone();
                                        window.defer(cx, move |window, cx| {
                                            let _ = rename.update(cx, |this, cx| {
                                                this.start_rename(id, title, window, cx)
                                            });
                                        });
                                    },
                                ))
                                .item(
                                    PopupMenuItem::new("Regenerate title")
                                        .disabled(busy)
                                        .on_click(move |_, _, cx| {
                                            let _ = regenerate.update(cx, |this, cx| {
                                                this.regenerate_title(id, cx)
                                            });
                                        }),
                                )
                                .separator()
                                .item(
                                    PopupMenuItem::new("Delete…").disabled(busy).on_click(
                                        move |_, window, cx| {
                                            let target = target.clone();
                                            let _ = delete.update(cx, |this, cx| {
                                                this.confirm_delete(target, window, cx)
                                            });
                                        },
                                    ),
                                )
                            })
                    })
            });

            command = command.group(CommandGroup::new().label(group.label.clone()).items(items));
        }

        let list = self.history.search.clone();
        let row_menu = move |this: &mut Self,
                             _: &ShowContextMenu,
                             window: &mut Window,
                             cx: &mut Context<Self>| {
            if let Some(index) = this.history.search.read(cx).selected_index()
                && let Some(id) = row_id(&rows, index)
            {
                this.request_row_menu(id, index, window, cx);
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        };

        v_flex()
            .id("conversation-history")
            .debug_selector(|| "conversation-history".to_owned())
            .flex_1()
            .min_h_0()
            .px(metrics.panel_gutter())
            .pt(metrics.spacing(4.))
            .pb(metrics.spacing(10.))
            .gap(metrics.spacing(8.))
            .child(
                div()
                    .id("conversation-search")
                    .capture_action(cx.listener(row_menu.clone()))
                    .capture_key_down(
                        cx.listener(|this, event, window, cx| this.search_key(event, window, cx)),
                    )
                    .child(
                        Input::new(&self.history.query)
                            .with_size(metrics.control_size())
                            .focus_bordered(search_ring)
                            .cleanable(true)
                            .prefix(
                                Icon::new(assets::IconName::Search)
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .accessibility_id("history.search")
                            .aria_label("Search conversations"),
                    ),
            )
            // A row is highlighted only while the pointer is over the list, or
            // after the arrow keys picked it.
            .child(
                div()
                    .id("conversation-list")
                    .on_action(cx.listener(row_menu))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .on_hover(move |hovered, window, cx| {
                        if !hovered {
                            list.update(cx, |list, cx| list.set_selected_index(None, window, cx));
                        }
                    })
                    .child(command),
            )
            .into_any_element()
    }
}

/// The Conversations screen's fields, the rename dialog's, and the delete
/// confirmation's.
pub(super) struct History {
    /// The list's search, kept so reopening starts empty and focused.
    pub search: Entity<CommandState>,
    /// The search field, which filters the list by title.
    pub query: Entity<InputState>,
    /// The rename dialog's field, and the conversation it renames.
    pub rename_input: Entity<InputState>,
    pub renaming: Option<SessionId>,
    /// A conversation whose title is being written again.
    pub retitling: Option<SessionId>,
    /// The row whose menu Shift-F10 requested, consumed on the next ChatView render.
    pub menu_request: Option<SessionId>,
    /// The delete confirmation's Cancel button, which takes focus as it opens, and
    /// its Delete conversation button.
    pub cancel_delete: FocusHandle,
    pub confirm_delete: FocusHandle,
}

pub(super) fn new_state(window: &mut Window, cx: &mut Context<ChatView>) -> History {
    let search = cx.new(|cx| CommandState::new(window, cx));
    let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search conversations"));
    cx.subscribe_in(&query, window, |this, query, event, window, cx| {
        if let InputEvent::Change = event {
            let text = query.read(cx).value();
            this.history.search.update(cx, |list, cx| {
                list.set_query(text.clone(), window, cx);
                if text.is_empty() {
                    list.set_selected_index(None, window, cx);
                }
            });
        }
    })
    .detach();
    let rename = cx.new(|cx| InputState::new(window, cx).placeholder("Conversation name"));
    cx.subscribe_in(&rename, window, |this, _, event, window, cx| {
        if let InputEvent::PressEnter { .. } = event {
            window.close_dialog(cx);
            this.finish_rename(cx);
        }
    })
    .detach();

    History {
        search,
        query,
        rename_input: rename,
        renaming: None,
        retitling: None,
        menu_request: None,
        cancel_delete: cx.focus_handle(),
        confirm_delete: cx.focus_handle(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use gpui_kit::{
        KeyUpEvent, Keystroke, MouseButton, TestAppContext, VisualTestContext, px, size,
    };

    use super::*;
    use crate::chat_view::alignment_tests::fixture;

    fn summary(n: u8, title: &str, updated_at_ms: u64, message_count: usize) -> SessionSummary {
        SessionSummary {
            id: serde_json::from_value(serde_json::json!(format!(
                "00000000-0000-0000-0000-0000000000{n:02}"
            )))
            .expect("id"),
            title: title.to_owned(),
            updated_at_ms,
            paused: false,
            pending_count: 0,
            message_count,
            has_chat_context: false,
        }
    }

    #[test]
    fn groups_by_day_and_hides_untouched_conversations_but_the_kept_ones() {
        const DAY: u64 = 86_400_000;
        let now_ms = 1_800_000_000_000;
        let sessions = [
            summary(1, "Rust lifetimes", now_ms - 1_000, 2),
            summary(2, UNTITLED, now_ms - 2_000, 0),
            summary(3, UNTITLED, now_ms - 3_000, 0),
            summary(4, "Postgres migration", now_ms - DAY - 1_000, 4),
            // Renamed to the placeholder after a reply.
            summary(5, UNTITLED, now_ms - DAY - 2_000, 2),
            SessionSummary {
                has_chat_context: true,
                ..summary(6, UNTITLED, now_ms - DAY - 3_000, 0)
            },
        ];
        let open = sessions[2].id;
        let with_unsaved_context = sessions[1].id;

        let groups = day_groups(
            &sessions,
            &[open, with_unsaved_context],
            halfstep_macos::local_time(now_ms),
        );
        let titles = groups
            .iter()
            .map(|group| {
                (
                    group.label.as_str(),
                    group
                        .sessions
                        .iter()
                        .map(|session| session.id)
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(titles.len(), 2, "today and yesterday");
        assert_eq!(
            titles[0].1,
            [sessions[0].id, with_unsaved_context, open],
            "an untouched conversation with an unsaved Context edit stays reachable"
        );
        assert_eq!(
            titles[1].1,
            [sessions[3].id, sessions[4].id, sessions[5].id],
            "a written-in conversation shows whatever its title, and saved context counts"
        );
    }

    #[test]
    fn search_keeps_titles_containing_the_query_in_any_case() {
        let sessions = [
            summary(1, "Rust lifetimes", 3, 2),
            summary(2, "Postgres migration", 2, 4),
            summary(3, "Trusting RUSTC", 1, 1),
        ];

        let titles = |query: &str| {
            matching(&sessions, query)
                .map(|session| session.title.as_str())
                .collect::<Vec<_>>()
        };

        assert_eq!(titles(" rust "), ["Rust lifetimes", "Trusting RUSTC"]);
        assert_eq!(
            titles(""),
            ["Rust lifetimes", "Postgres migration", "Trusting RUSTC"]
        );
        assert!(
            titles("python").is_empty(),
            "nothing matches, so the list is empty"
        );
    }

    /// Opens Conversations on `sessions`, newest first.
    fn open_history(
        cx: &mut TestAppContext,
        sessions: Vec<SessionSummary>,
    ) -> (VisualTestContext, Entity<ChatView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(700.))), |window, cx| {
                let mut chat = fixture(window, cx);
                chat.sessions = sessions;
                chat
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        window_cx.update(|window, cx| view.update(cx, |chat, cx| chat.show_history(window, cx)));
        draw(&mut window_cx);

        (window_cx, view)
    }

    fn draw(window_cx: &mut VisualTestContext) {
        window_cx.run_until_parked();
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    /// Presses and releases each key with a frame between: a menu opens a frame after
    /// its key, and a button answers the release.
    pub(in crate::chat_view) fn press(window_cx: &mut VisualTestContext, keys: &'static str) {
        for key in keys.split(' ') {
            window_cx.simulate_keystrokes(key);
            window_cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse(key).expect("keystroke"),
            });
            draw(window_cx);
        }
    }

    fn menu_is_open(window_cx: &mut VisualTestContext) -> bool {
        window_cx.update(|window, _| {
            window
                .context_stack()
                .iter()
                .any(|context| context.contains("PopupMenu"))
        })
    }

    fn list_is_focused(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> bool {
        window_cx.update(|window, cx| {
            view.read(cx)
                .history
                .search
                .focus_handle(cx)
                .is_focused(window)
        })
    }

    fn search_is_focused(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> bool {
        window_cx.update(|window, cx| {
            view.read(cx)
                .history
                .query
                .focus_handle(cx)
                .is_focused(window)
        })
    }

    fn cancel_is_focused(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> bool {
        window_cx.update(|window, cx| view.read(cx).history.cancel_delete.is_focused(window))
    }

    fn delete_target(window_cx: &VisualTestContext, view: &Entity<ChatView>) -> Option<SessionId> {
        view.read_with(window_cx, |chat, _| match &chat.screen {
            Screen::ConfirmDelete(target) => Some(target.id),
            _ => None,
        })
    }

    fn three_sessions() -> Vec<SessionSummary> {
        vec![
            summary(11, "Rust lifetimes", 3, 2),
            summary(12, "Postgres migration", 2, 4),
            summary(13, "Trusting RUSTC", 1, 1),
        ]
    }

    #[gpui::test]
    fn shift_f10_opens_the_highlighted_rows_menu_and_delete_still_asks(cx: &mut TestAppContext) {
        let sessions = three_sessions();
        let second = sessions[1].id;
        let (mut window_cx, view) = open_history(cx, sessions);

        press(&mut window_cx, "down down shift-f10");
        assert!(menu_is_open(&mut window_cx), "Shift-F10 opens the menu");

        press(&mut window_cx, "down down down enter");
        assert!(!menu_is_open(&mut window_cx));
        assert_eq!(
            delete_target(&window_cx, &view),
            Some(second),
            "Delete… asks about the highlighted conversation"
        );
        assert!(
            cancel_is_focused(&mut window_cx, &view),
            "the confirmation opens on Cancel"
        );

        press(&mut window_cx, "enter");
        assert_eq!(
            view.read_with(&window_cx, |chat, _| {
                (matches!(chat.screen, Screen::History), chat.sessions.len())
            }),
            (true, 3),
            "Return on the confirmation keeps the conversation"
        );
        assert!(search_is_focused(&mut window_cx, &view));

        press(&mut window_cx, "shift-f10");
        window_cx.executor().advance_clock(ui_kit::SCREEN_ENTER * 2);
        window_cx.update(|window, cx| window.simulate_next_frame(cx));
        draw(&mut window_cx);
        assert!(
            menu_is_open(&mut window_cx),
            "the menu outlasts the screen's entrance"
        );

        press(&mut window_cx, "down down down enter tab");
        assert_eq!(delete_target(&window_cx, &view), Some(second));
        assert!(
            !cancel_is_focused(&mut window_cx, &view),
            "Tab moves on to Delete conversation"
        );

        press(&mut window_cx, "escape");
        assert!(
            view.read_with(&window_cx, |chat, _| matches!(chat.screen, Screen::History)),
            "Escape cancels the confirmation"
        );
        assert!(search_is_focused(&mut window_cx, &view));
    }

    #[gpui::test]
    fn renaming_from_the_keyboard_returns_focus_to_the_list(cx: &mut TestAppContext) {
        let sessions = three_sessions();
        let first = sessions[0].id;
        let (mut window_cx, view) = open_history(cx, sessions);
        let rename_is_open = |window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| {
                window.has_active_dialog(cx)
                    && view
                        .read(cx)
                        .history
                        .rename_input
                        .focus_handle(cx)
                        .is_focused(window)
            })
        };

        press(&mut window_cx, "down shift-f10 down enter");
        assert!(rename_is_open(&mut window_cx), "the field takes the typing");
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| {
                (
                    chat.history.renaming,
                    chat.history.rename_input.read(cx).value().to_string(),
                )
            }),
            (Some(first), "Rust lifetimes".to_owned())
        );

        press(&mut window_cx, "escape");
        assert!(!window_cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(
            view.read_with(&window_cx, |chat, _| matches!(chat.screen, Screen::History)),
            "Escape closes only the dialog"
        );
        assert!(list_is_focused(&mut window_cx, &view));

        press(&mut window_cx, "shift-f10 down enter");
        assert!(
            rename_is_open(&mut window_cx),
            "the highlight is still there"
        );
        press(&mut window_cx, "enter");
        assert!(!window_cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(list_is_focused(&mut window_cx, &view));

        press(&mut window_cx, "down");
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| chat
                .history
                .search
                .read(cx)
                .selected_index()),
            Some(IndexPath::new(1).section(0)),
            "the arrow keys go on from the renamed row"
        );
    }

    #[gpui::test]
    fn shift_f10_leaves_the_search_menu_available_without_a_highlight(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_history(cx, three_sessions());

        press(&mut window_cx, "shift-f10");
        assert!(!menu_is_open(&mut window_cx), "the search field has no row");
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| {
                chat.history.query.read(cx).context_menu_offset()
            }),
            Some(0),
            "the search field can open its edit menu at the caret"
        );

        press(&mut window_cx, "down");
        window_cx.update(|window, cx| {
            let list = view.read(cx).history.search.clone();
            list.update(cx, |list, cx| list.set_selected_index(None, window, cx));
        });
        draw(&mut window_cx);
        assert!(list_is_focused(&mut window_cx, &view));

        press(&mut window_cx, "shift-f10 down down down enter");
        assert!(!menu_is_open(&mut window_cx));
        assert!(
            view.read_with(&window_cx, |chat, _| matches!(chat.screen, Screen::History)),
            "no row is guessed"
        );
    }

    #[gpui::test]
    fn shift_f10_follows_the_highlight_in_a_filtered_list(cx: &mut TestAppContext) {
        const DAY: u64 = 86_400_000;
        let sessions = vec![
            summary(11, "Postgres migration", 9 * DAY, 4),
            summary(12, "Rust lifetimes", 9 * DAY - 1, 2),
            summary(13, "Trusting RUSTC", 5 * DAY, 1),
        ];
        let (first_match, second_match) = (sessions[1].id, sessions[2].id);
        let (mut window_cx, view) = open_history(cx, sessions);

        window_cx.simulate_input("rust");
        draw(&mut window_cx);
        press(&mut window_cx, "shift-f10 down down down enter");
        assert_eq!(
            delete_target(&window_cx, &view),
            Some(first_match),
            "typing highlights the first match, and the search field keeps focus"
        );

        press(&mut window_cx, "escape");
        assert!(search_is_focused(&mut window_cx, &view));
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| {
                chat.history.query.read(cx).value().to_string()
            }),
            "rust",
            "Escape cancels the confirmation without clearing the search"
        );

        press(&mut window_cx, "down shift-f10 down down down enter");
        assert_eq!(
            delete_target(&window_cx, &view),
            Some(second_match),
            "a match in a later day group"
        );
    }

    #[gpui::test]
    fn the_menu_follows_the_highlight_past_the_first_page(cx: &mut TestAppContext) {
        let sessions: Vec<_> = (1..=90).map(|n| summary(n, "Draft", 1, 2)).collect();
        let last = sessions.last().expect("last conversation").id;
        let (mut window_cx, view) = open_history(cx, sessions);

        press(&mut window_cx, "up shift-f10 down down down enter");

        assert_eq!(delete_target(&window_cx, &view), Some(last));
    }

    const FIRST_ROW: &str = "conversation-row-00000000-0000-0000-0000-000000000001";

    fn scroll_past_highlight(
        cx: &mut TestAppContext,
    ) -> (VisualTestContext, Entity<ChatView>, SessionId) {
        use gpui_kit::{ScrollDelta, ScrollEvent, point};

        let sessions: Vec<_> = (1..=90).map(|n| summary(n, "Draft", 1, 2)).collect();
        let first = sessions[0].id;
        let (mut window_cx, view) = open_history(cx, sessions);
        let row = window_cx
            .debug_bounds(FIRST_ROW)
            .expect("first row visible");
        window_cx.simulate_mouse_move(row.center(), None, Default::default());
        press(&mut window_cx, "up down");

        window_cx.simulate_event(ScrollEvent {
            position: row.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-2000.))),
            ..Default::default()
        });
        draw(&mut window_cx);
        assert!(window_cx.debug_bounds(FIRST_ROW).is_none());
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| chat
                .history
                .search
                .read(cx)
                .selected_index()),
            Some(IndexPath::new(0).section(0))
        );

        (window_cx, view, first)
    }

    #[gpui::test]
    fn shift_f10_brings_the_highlight_back_after_scrolling_away(cx: &mut TestAppContext) {
        let (mut window_cx, view, first) = scroll_past_highlight(cx);

        press(&mut window_cx, "shift-f10");
        assert!(
            menu_is_open(&mut window_cx),
            "the offscreen row's menu opens"
        );
        press(&mut window_cx, "down down down enter");
        assert_eq!(delete_target(&window_cx, &view), Some(first));
    }

    #[gpui::test]
    fn shift_f10_reveals_the_highlight_after_a_full_view_redraw(cx: &mut TestAppContext) {
        let (mut window_cx, view, first) = scroll_past_highlight(cx);

        window_cx.update(|_, cx| view.update(cx, |_, cx| cx.notify()));
        draw(&mut window_cx);
        assert!(window_cx.debug_bounds(FIRST_ROW).is_none());

        press(&mut window_cx, "shift-f10 down down down enter");
        assert_eq!(delete_target(&window_cx, &view), Some(first));
    }

    #[gpui::test]
    fn a_menu_request_is_dropped_when_its_frame_is_another_screen(cx: &mut TestAppContext) {
        let sessions = three_sessions();
        let first = sessions[0].id;
        let (mut window_cx, view) = open_history(cx, sessions);

        press(&mut window_cx, "down");
        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.request_row_menu(first, IndexPath::new(0).section(0), window, cx);
                chat.back_to_conversation(window, cx);
            })
        });
        draw(&mut window_cx);
        assert_eq!(
            view.read_with(&window_cx, |chat, _| chat.history.menu_request),
            None
        );

        window_cx.update(|window, cx| view.update(cx, |chat, cx| chat.show_history(window, cx)));
        draw(&mut window_cx);
        assert!(
            !menu_is_open(&mut window_cx),
            "coming back to Conversations opens no menu"
        );

        press(&mut window_cx, "down shift-f10 down down down enter");
        assert_eq!(
            delete_target(&window_cx, &view),
            Some(first),
            "the next Shift-F10 opens its menu once"
        );
    }

    #[gpui::test]
    fn escape_closes_the_menu_before_it_leaves_conversations(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_history(cx, three_sessions());

        window_cx.simulate_input("rust");
        draw(&mut window_cx);
        press(&mut window_cx, "down shift-f10");
        assert!(menu_is_open(&mut window_cx));

        press(&mut window_cx, "escape");
        assert!(!menu_is_open(&mut window_cx));
        assert!(
            list_is_focused(&mut window_cx, &view),
            "focus returns to the list"
        );
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| {
                (
                    matches!(chat.screen, Screen::History),
                    chat.history.query.read(cx).value().to_string(),
                    chat.history.search.read(cx).selected_index(),
                )
            }),
            (true, "rust".to_owned(), Some(IndexPath::new(1).section(0))),
            "the screen, the search and the highlight are untouched"
        );

        press(&mut window_cx, "escape");
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| {
                (
                    matches!(chat.screen, Screen::History),
                    chat.history.query.read(cx).value().to_string(),
                )
            }),
            (true, String::new()),
            "the next Escape clears the search"
        );
        press(&mut window_cx, "escape shift-f10");
        assert!(!menu_is_open(&mut window_cx));
        assert!(
            view.read_with(&window_cx, |chat, _| matches!(
                chat.screen,
                Screen::Conversation
            )),
            "the last Escape leaves, and the conversation has no row menu"
        );
    }

    #[gpui::test]
    fn a_busy_conversation_list_opens_the_menu_with_its_items_off(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_history(cx, three_sessions());
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.busy = true;
                cx.notify();
            })
        });

        press(&mut window_cx, "down shift-f10");
        assert!(menu_is_open(&mut window_cx));
        press(&mut window_cx, "down enter down enter down enter");
        assert_eq!(
            view.read_with(&window_cx, |chat, _| {
                (
                    matches!(chat.screen, Screen::History),
                    chat.history.renaming,
                )
            }),
            (true, None)
        );
    }

    #[gpui::test]
    fn a_right_click_still_opens_the_same_menu(cx: &mut TestAppContext) {
        let sessions = three_sessions();
        let third = sessions[2].id;
        let (mut window_cx, view) = open_history(cx, sessions);
        let row = window_cx
            .debug_bounds("conversation-row-00000000-0000-0000-0000-000000000013")
            .expect("third row rendered");

        window_cx.simulate_mouse_move(row.center(), None, Default::default());
        window_cx.simulate_mouse_down(row.center(), MouseButton::Right, Default::default());
        window_cx.simulate_mouse_up(row.center(), MouseButton::Right, Default::default());
        draw(&mut window_cx);
        assert!(menu_is_open(&mut window_cx));

        press(&mut window_cx, "down down down enter");
        assert_eq!(delete_target(&window_cx, &view), Some(third));
    }
}
