//! The Conversations screen: a searchable Kit command list, grouped by the day each
//! conversation was last active. A row opens its conversation; its context menu
//! renames it, regenerates its title, or deletes it.

use gpui_kit::base::actions::{Confirm, SelectDown, SelectUp};
use gpui_kit::component::{
    ActiveTheme, Icon, IndexPath, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    command::{Command, CommandGroup, CommandItem, CommandState},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    AnyElement, Context, Entity, Focusable, IntoElement, ParentElement, Styled, Window, assets,
    div, prelude::*,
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

    /// Asks for a new name in a dialog, starting from the current one.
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
                .w(gpui_kit::px(360.))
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

    pub(super) fn render_history(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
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
        let ids: Vec<Vec<SessionId>> = groups
            .iter()
            .map(|group| group.sessions.iter().map(|session| session.id).collect())
            .collect();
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
                let ids = ids.clone();
                move |index: IndexPath, window, cx| {
                    let Some(id) = ids
                        .get(index.section)
                        .and_then(|group| group.get(index.row))
                        .copied()
                    else {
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
                            .child("open · right-click for more"),
                    )
                    .child("Stored locally. Conversations never expire automatically.")
            });

        for group in &groups {
            let items = group.sessions.iter().map(|session| {
                let session = (*session).clone();
                let id = session.id;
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
                            .context_menu(move |menu, _, _| {
                                let rename = view.clone();
                                let regenerate = view.clone();
                                let delete = view.clone();
                                let target = target.clone();
                                let title = target.title.clone();

                                menu.item(PopupMenuItem::new("Rename…").disabled(busy).on_click(
                                    move |_, window, cx| {
                                        let title = title.clone();
                                        let _ = rename.update(cx, |this, cx| {
                                            this.start_rename(id, title, window, cx)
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
                                        move |_, _, cx| {
                                            let target = target.clone();
                                            let _ = delete.update(cx, |this, cx| {
                                                this.screen = Screen::ConfirmDelete(target);
                                                cx.notify();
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

/// The Conversations screen's fields, and the rename dialog's.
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
