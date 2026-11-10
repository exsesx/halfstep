//! A rail of ticks at the conversation's trailing edge, where a scrollbar would
//! be, one for each message sent,
//! for moving through a long conversation. Ticks for the turns on screen are lit;
//! hovering a tick grows it and previews that turn, and clicking it, or its
//! preview, scrolls the message to the top. From the keyboard the rail is one
//! tab stop: the arrow keys choose a tick, and Return or Space goes to its turn.

use std::{cell::RefCell, collections::BTreeSet, rc::Rc, time::Duration};

use gpui_kit::base::animation::Lerp;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::{
    ActiveTheme, ThemeStyled as _, h_flex, hover_card::HoverCard,
    message_scroller::MessageScrollerState, v_flex,
};
use gpui_kit::{
    Anchor, Animation, AnimationExt, AnyElement, App, Bounds, Context, ElementId, Entity,
    FocusHandle, FontWeight, KeyDownEvent, MouseButton, Orientation, Pixels, Role, SharedString,
    WeakEntity, Window, canvas, div, prelude::*, px,
};
use halfstep_core::{Message, Role as MessageRole, SessionSnapshot, split_message};

use super::{ChatView, in_transcript};
use crate::{appearance::UiMetrics, ui_kit};

/// Characters kept from the message sent; the card clamps it to two lines.
const PROMPT_CHARACTERS: usize = 160;

/// Characters kept from the reply; the card clamps it to three lines.
const REPLY_CHARACTERS: usize = 240;

/// Characters of the message sent that name a tick to assistive technology.
const LABEL_CHARACTERS: usize = 60;

/// One turn has nowhere to move to, so the rail waits for a second.
const MIN_TURNS: usize = 2;

/// Tallest the rail grows. Past it, ticks pack closer instead.
const MAX_RAIL_HEIGHT: Pixels = px(360.);

/// Closest the ticks pack, so each keeps a hover target.
const MIN_PITCH: Pixels = px(4.);

/// Most ticks drawn, as many as `MAX_RAIL_HEIGHT` holds at `MIN_PITCH`. Each tick
/// has its own hover card, transitions, and listeners every frame, so a longer
/// conversation shares its turns out evenly between ticks.
const MAX_TICKS: usize = 90;

/// Opening and closing take the same time, so moving along the rail swaps one
/// card for the next instead of leaving a gap or showing two.
const HOVER_DELAY: Duration = Duration::from_millis(100);

/// A hovered tick grows and brightens quickly, so it keeps up with the pointer.
const TICK_GROW: Duration = Duration::from_millis(140);

/// Ticks light and dim a little slower as turns scroll in and out of view.
const TICK_LIGHT: Duration = Duration::from_millis(200);

/// The preview fades in as the hover card opens.
const CARD_FADE: Duration = Duration::from_millis(140);

/// How far the preview drifts toward the rail as it fades in. Reduce Motion
/// keeps only the fade.
const CARD_TRAVEL: Pixels = px(4.);

const TICK_THICKNESS: Pixels = px(2.);

/// One message sent and the start of its reply, as the rail shows them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Turn {
    /// The message's row in the transcript list.
    pub(super) index: usize,
    pub(super) prompt: SharedString,
    pub(super) reply: Option<SharedString>,
}

/// The transcript's turns in order. Queued messages are not sent yet, so they
/// have none; a reply is the first one with something to show. `preview_of`
/// previews a message, given its row and the characters to keep; see [`preview`].
/// Whether `session` has the turns a rail needs. Without them the transcript
/// shows Kit's scrollbar instead, so one long reply can still be dragged through.
pub(super) fn has_rail_turns(session: &SessionSnapshot) -> bool {
    session
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User && in_transcript(session, message))
        .nth(MIN_TURNS - 1)
        .is_some()
}

fn turns(
    session: &SessionSnapshot,
    preview_of: impl Fn(usize, &Message, usize) -> Option<SharedString>,
) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();

    for (index, message) in session.messages.iter().enumerate() {
        if !in_transcript(session, message) {
            continue;
        }

        match message.role {
            MessageRole::User => turns.push(Turn {
                index,
                prompt: preview_of(index, message, PROMPT_CHARACTERS).unwrap_or_default(),
                reply: None,
            }),
            MessageRole::Assistant => {
                if let Some(turn) = turns.last_mut().filter(|turn| turn.reply.is_none()) {
                    turn.reply = preview_of(index, message, REPLY_CHARACTERS);
                }
            }
            MessageRole::System => {}
        }
    }

    turns
}

/// The message as one line of plain text: Markdown markers and code fences
/// dropped, whitespace folded, cut to `limit` characters. A message with only
/// attachments is described; an empty one has no preview.
fn preview(message: &Message, limit: usize) -> Option<SharedString> {
    let parts = split_message(&message.content);
    let words = parts
        .typed
        .lines()
        .map(|line| line.trim_start().trim_start_matches(['#', '>']))
        .filter(|line| !line.starts_with("```"))
        .flat_map(str::split_whitespace)
        .map(|word| word.replace(['*', '`'], ""))
        .filter(|word| !word.is_empty());
    let mut text = String::new();
    let mut characters = 0;

    // One character past `limit` is enough for `truncate` to mark the cut.
    for word in words {
        if characters > limit {
            break;
        }

        if !text.is_empty() {
            text.push(' ');
            characters += 1;
        }
        text.push_str(&word);
        characters += word.chars().count();
    }

    if !text.is_empty() {
        return Some(truncate(&text, limit).into());
    }

    match (parts.attachments.as_slice(), message.images.len()) {
        ([], 0) => None,
        ([only], 0) => Some(truncate(&only.name, limit).into()),
        ([], 1) => {
            let only = &message.images[0];
            let label = if only.is_pdf() {
                truncate(only.name.as_deref().unwrap_or("PDF"), limit)
            } else {
                "Image".to_owned()
            };

            Some(label.into())
        }
        ([], _) => halfstep_core::describe_attachments(&message.images).map(Into::into),
        (texts, images) => Some(format!("{} attachments", texts.len() + images).into()),
    }
}

fn truncate(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(limit).collect();

    if chars.next().is_some() {
        format!("{}…", prefix.trim_end())
    } else {
        prefix
    }
}

/// Which transcript rows were on screen in the last frame. Kit keeps the rows'
/// positions to itself, so each row reports where it was drawn.
#[derive(Default)]
pub(super) struct VisibleRows {
    viewport: Bounds<Pixels>,
    drawn: BTreeSet<usize>,
    /// What the view last rendered in the rail's place.
    rail: Rail,
    /// Whether this conversation has been seen taller than its view. Kept, so a
    /// bounce at either end, which moves the list past its edge, cannot hide the
    /// rail for a frame.
    overflowed: bool,
}

/// The rail as the view last rendered it.
#[derive(Debug, Default, PartialEq)]
enum Rail {
    /// Fewer than `MIN_TURNS` turns. Only a new snapshot brings the rail, and a
    /// new snapshot draws the view anyway.
    #[default]
    Hidden,
    /// Enough turns, but the transcript has not scrolled yet.
    Waiting,
    /// Drawn with these rows lit.
    Shown(BTreeSet<usize>),
}

impl VisibleRows {
    /// Starts over for another conversation.
    pub(super) fn forget_overflow(&mut self) {
        self.overflowed = false;
    }

    /// Whether the view must draw once more for the rail to match the frame
    /// just laid out: lit rows changed, or the transcript began to scroll.
    /// Nothing else asks for a frame, so an idle conversation stays idle.
    fn wants_frame(&self, scrolls: bool) -> bool {
        match &self.rail {
            Rail::Hidden => false,
            Rail::Waiting => scrolls,
            Rail::Shown(shown) => self.drawn != *shown,
        }
    }
}

/// The outline's column, inside the panel's trailing margin.
fn rail_width(metrics: UiMetrics) -> Pixels {
    metrics.spacing(20.)
}

/// Where transcript text starts: the panel margin, like the header and composer.
pub(super) fn transcript_leading(metrics: UiMetrics) -> Pixels {
    metrics.panel_gutter()
}

/// Room after transcript text: the outline's column and the panel margin.
pub(super) fn transcript_trailing(metrics: UiMetrics) -> Pixels {
    metrics.panel_gutter() + rail_width(metrics) + metrics.spacing(6.)
}

pub(super) type SharedRows = Rc<RefCell<VisibleRows>>;

/// The outline rail's state between frames.
pub(super) struct Outline {
    /// The tick under the pointer, which grows while hovered.
    pub hover: Option<usize>,
    /// The rail's one tab stop.
    pub focus: FocusHandle,
    /// The tick the arrow keys last chose; forgotten when the rail loses focus.
    pub cursor: Option<usize>,
    /// Which transcript rows were last drawn in view.
    pub rows: SharedRows,
}

impl Outline {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            hover: None,
            focus: cx.focus_handle().tab_stop(true),
            cursor: None,
            rows: SharedRows::default(),
        }
    }
}

/// Laid under the transcript, before its rows: starts the frame's record.
pub(super) fn track_viewport(rows: SharedRows) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            let mut rows = rows.borrow_mut();
            rows.viewport = bounds;
            rows.drawn.clear();
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Laid inside a row: records the row if any of it is in view.
pub(super) fn track_row(rows: SharedRows, index: usize) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            let mut rows = rows.borrow_mut();
            if bounds.intersect(&rows.viewport).size.height > px(0.) {
                rows.drawn.insert(index);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Laid after the rows: when the rail no longer matches the frame just laid
/// out, draws the view once more so the rail catches up.
pub(super) fn settle_rows(
    rows: SharedRows,
    scroller: Entity<MessageScrollerState>,
    view: WeakEntity<ChatView>,
) -> impl IntoElement {
    canvas(
        move |_, window, cx| {
            let scrolls = transcript_scrolls(scroller.read(cx));
            if rows.borrow().wants_frame(scrolls) {
                window.on_next_frame(move |_, cx| {
                    let _ = view.update(cx, |_, cx| cx.notify());
                });
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Whether the transcript is taller than its view. Kit keeps the list's extent
/// to itself, so this reads it from where the list stands: off its first row, or
/// scrolled away from the newest text.
fn transcript_scrolls(scroller: &MessageScrollerState) -> bool {
    let top = scroller.logical_scroll_top();
    // Right after a jump to the end, the top row is the row count until the list
    // next lays out.
    let settled = top.item_ix < scroller.item_count();

    scroller.is_scrolled_up() || (settled && (top.item_ix > 0 || top.offset_in_item > px(0.)))
}

/// Whether any of each turn's rows, its message or a reply, is in view.
fn turns_in_view(turns: &[Turn], drawn: &BTreeSet<usize>) -> Vec<bool> {
    turns
        .iter()
        .enumerate()
        .map(|(position, turn)| {
            let end = turns
                .get(position + 1)
                .map_or(usize::MAX, |next| next.index);

            drawn.range(turn.index..end).next().is_some()
        })
        .collect()
}

/// The turns that get a tick, with whether each is lit: every turn, or for more
/// than [`MAX_TICKS`], the first of each even share, lit when any turn it stands
/// for is in view.
fn thin(turns: Vec<Turn>, in_view: Vec<bool>) -> (Vec<Turn>, Vec<bool>) {
    let share = turns.len().div_ceil(MAX_TICKS).max(1);

    if share == 1 {
        return (turns, in_view);
    }

    let lit = in_view
        .chunks(share)
        .map(|shared| shared.contains(&true))
        .collect();

    (turns.into_iter().step_by(share).collect(), lit)
}

/// Distance between ticks: a comfortable step, closer when that would make the
/// rail taller than `MAX_RAIL_HEIGHT`. Each tick's hit target fills its step.
fn pitch(metrics: UiMetrics, count: usize) -> Pixels {
    let fitted = MAX_RAIL_HEIGHT / count.max(1) as f32;

    metrics.spacing(12.).min(fitted).max(MIN_PITCH)
}

impl ChatView {
    /// The rail, once the conversation has turns to move between and scrolls.
    pub(super) fn render_outline(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let turns = self
            .snapshot
            .as_ref()
            .map(|session| {
                turns(session, |index, message, limit| {
                    self.preview(index, message, limit)
                })
            })
            .unwrap_or_default();
        let scrolls = transcript_scrolls(self.scroller.read(cx));
        let in_view = {
            let mut rows = self.outline.rows.borrow_mut();
            if turns.len() < MIN_TURNS {
                rows.rail = Rail::Hidden;
                return None;
            }

            rows.overflowed |= scrolls;
            if !rows.overflowed {
                rows.rail = Rail::Waiting;
                return None;
            }

            rows.rail = Rail::Shown(rows.drawn.clone());

            turns_in_view(&turns, &rows.drawn)
        };
        let (turns, in_view) = thin(turns, in_view);

        let metrics = UiMetrics::read(cx);
        let pitch = pitch(metrics, turns.len());
        let rest = metrics.spacing(10.);
        let long = metrics.spacing(16.);
        let idle = cx.theme().muted_foreground.opacity(0.45);
        let lit = cx.theme().foreground;
        let hovered = self.outline.hover;
        let focused = ui_kit::keyboard_focused("outline-focus", &self.outline.focus, window, cx);
        // Until an arrow key moves it, the keyboard starts from the turn in view.
        let cursor = self
            .outline
            .cursor
            .unwrap_or_else(|| in_view.iter().position(|lit| *lit).unwrap_or(0))
            .min(turns.len() - 1);
        let indices = turns.iter().map(|turn| turn.index).collect::<Vec<_>>();

        let ticks = turns
            .into_iter()
            .enumerate()
            .map(|(position, turn)| {
                let Turn {
                    index,
                    prompt,
                    reply,
                } = turn;
                let light = transition(
                    ElementId::from(("outline-tick-light", position)),
                    if in_view[position] { 1. } else { 0. },
                    Transition::new(TICK_LIGHT).ease(ui_kit::ease_out()),
                    window,
                    cx,
                );
                let chosen = hovered == Some(position) || (focused && cursor == position);
                let emphasis = transition(
                    ElementId::from(("outline-tick-emphasis", position)),
                    if chosen { 1. } else { 0. },
                    Transition::new(TICK_GROW).ease(ui_kit::ease_out()),
                    window,
                    cx,
                );
                let label = format!("Go to “{}”", truncate(&prompt, LABEL_CHARACTERS));
                let view = cx.weak_entity();

                let row = h_flex()
                    .id(("outline-tick", position))
                    .debug_selector(move || format!("outline-tick-{position}"))
                    .w_full()
                    .h(pitch)
                    // Ticks hug the panel's edge and grow toward the text.
                    .justify_end()
                    .cursor_pointer()
                    .role(Role::Button)
                    .aria_label(label)
                    .when(cursor == position, |row| row.aria_active_descendant())
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.hover_outline_tick(position, *hovered, cx)
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.jump_to_turn(index, cx)))
                    .child(
                        div()
                            .h(TICK_THICKNESS)
                            .w(rest.lerp(&long, emphasis))
                            .rounded_full()
                            .bg(idle.lerp(&lit, light.max(emphasis))),
                    );

                HoverCard::new(("outline-card", position))
                    .anchor(Anchor::RightCenter)
                    .open_delay(HOVER_DELAY)
                    .close_delay(HOVER_DELAY)
                    .trigger(row)
                    .content(move |_, _, cx| {
                        let view = view.clone();
                        let travel = if cx.reduce_motion() {
                            px(0.)
                        } else {
                            CARD_TRAVEL
                        };

                        v_flex()
                            .id("outline-card")
                            .debug_selector(|| "outline-card".to_owned())
                            .relative()
                            .w(metrics.text(260.))
                            .gap(metrics.spacing(4.))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| this.jump_to_turn(index, cx));
                            })
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_clamp(2)
                                    .child(prompt.clone()),
                            )
                            .when_some(reply.clone(), |this, reply| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .line_clamp(3)
                                        .child(reply),
                                )
                            })
                            .with_animation(
                                ("outline-card-fade", position),
                                Animation::new(CARD_FADE).with_easing(ui_kit::ease_out()),
                                move |card, delta| card.opacity(delta).left(travel * (1. - delta)),
                            )
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        Some(
            v_flex()
                .id("conversation-outline")
                .debug_selector(|| "conversation-outline".to_owned())
                .track_focus(&self.outline.focus)
                .role(Role::Toolbar)
                .aria_label("Conversation outline")
                .aria_orientation(Orientation::Vertical)
                // A tick's click leaves focus where it was, as a button's does.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    this.outline_key(event, cursor, &indices, cx)
                }))
                .absolute()
                .top_0()
                .bottom_0()
                .right(metrics.panel_gutter())
                .w(rail_width(metrics))
                .justify_center()
                .rounded(cx.theme().radius)
                .children(ticks)
                .when(focused, |rail| rail.focus_ring_style(window, cx))
                .into_any_element(),
        )
    }

    /// The message's preview, kept on its view until the message changes. A
    /// message is always previewed at its role's `limit`, so one kept preview fits.
    fn preview(&self, index: usize, message: &Message, limit: usize) -> Option<SharedString> {
        match self.message_views.get(index) {
            Some(view) => view.preview.get_or_init(|| preview(message, limit)).clone(),
            None => preview(message, limit),
        }
    }

    fn hover_outline_tick(&mut self, position: usize, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            self.outline.hover = Some(position);
        } else if self.outline.hover == Some(position) {
            self.outline.hover = None;
        }
        cx.notify();
    }

    /// Moves the rail's chosen tick, or goes to its turn. `cursor` is the tick
    /// chosen when the rail was drawn, and `indices` each turn's transcript row.
    fn outline_key(
        &mut self,
        event: &KeyDownEvent,
        cursor: usize,
        indices: &[usize],
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }

        let last = indices.len().saturating_sub(1);
        let current = self.outline.cursor.unwrap_or(cursor).min(last);
        let target = match event.keystroke.key.as_str() {
            "up" => current.saturating_sub(1),
            "down" => (current + 1).min(last),
            "home" => 0,
            "end" => last,
            "enter" | "space" => {
                if let Some(&index) = indices.get(current) {
                    self.jump_to_turn(index, cx);
                }
                cx.stop_propagation();

                return;
            }
            _ => return,
        };

        self.outline.cursor = Some(target);
        cx.stop_propagation();
        cx.notify();
    }

    /// Scrolls the turn's message to the top. The list stops following new text,
    /// so "Jump to latest" offers the way back.
    fn jump_to_turn(&mut self, index: usize, cx: &mut Context<Self>) {
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_item(index, cx));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AppContext, Bounds, Modifiers, Point, TestAppContext, VisualTestContext, WindowBounds,
        WindowOptions, size,
    };

    use super::*;
    use crate::chat_view::alignment_tests::fixture_with;

    fn turns(session: &SessionSnapshot) -> Vec<Turn> {
        super::turns(session, |_, message, limit| preview(message, limit))
    }

    #[test]
    fn a_long_conversation_shares_its_turns_between_at_most_the_tick_limit() {
        let all = (0..200)
            .map(|index| Turn {
                index: index * 2,
                prompt: SharedString::default(),
                reply: None,
            })
            .collect::<Vec<_>>();
        let mut in_view = vec![false; all.len()];
        in_view[5] = true;

        let (kept, lit) = thin(all.clone(), in_view);

        assert!(kept.len() <= MAX_TICKS);
        assert_eq!(kept.len(), lit.len());
        assert_eq!(kept[0].index, 0);
        assert_eq!(kept[1].index, 6, "each tick stands for three turns");
        assert_eq!(lit.iter().position(|lit| *lit), Some(1));

        let few = all[..10].to_vec();
        assert_eq!(thin(few.clone(), vec![false; 10]).0, few);
    }

    /// A saved conversation of `(role, content, status)` messages, none queued.
    fn conversation(messages: &[(&str, &str, &str)]) -> SessionSnapshot {
        let messages = messages
            .iter()
            .enumerate()
            .map(|(number, (role, content, status))| {
                serde_json::json!({
                    "id": format!("00000000-0000-0000-0000-{:012}", number + 1),
                    "role": role,
                    "content": content,
                    "status": status,
                    "created_at_ms": 0,
                    "run_id": null
                })
            })
            .collect::<Vec<_>>();

        serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-100000000000",
            "title": "Outline fixture",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "paused": false,
            "last_error": null,
            "messages": messages,
            "pending": [], "runs": [], "working_state": []
        }))
        .expect("valid outline fixture")
    }

    /// `count` turns, each with a reply long enough that a few fill the window.
    fn long_conversation(count: usize) -> SessionSnapshot {
        let reply = "A long answer that wraps over several lines. ".repeat(30);
        let prompts = (0..count)
            .map(|turn| format!("Question {turn}"))
            .collect::<Vec<_>>();
        let messages = prompts
            .iter()
            .flat_map(|prompt| {
                [
                    ("User", prompt.as_str(), "Complete"),
                    ("Assistant", reply.as_str(), "Complete"),
                ]
            })
            .collect::<Vec<_>>();

        conversation(&messages)
    }

    fn init(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
    }

    fn open(
        session: SessionSnapshot,
        height: f32,
        cx: &mut TestAppContext,
    ) -> (VisualTestContext, gpui_kit::Entity<ChatView>) {
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(440.), px(height)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| fixture_with(session, window, cx)),
            )
            .expect("open outline fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        draw(&mut window_cx);

        (window_cx, view)
    }

    fn draw(window_cx: &mut VisualTestContext) {
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    #[test]
    fn turns_pair_each_message_sent_with_the_first_reply_that_shows_something() {
        let session = conversation(&[
            ("User", "First question", "Complete"),
            ("Assistant", "", "Interrupted"),
            (
                "Assistant",
                "## Answer\n\nUse **this** `crate`.",
                "Complete",
            ),
            ("Assistant", "A later reply", "Complete"),
            ("User", "Second\n  question", "Complete"),
            ("Assistant", "", "Streaming"),
        ]);

        assert_eq!(
            turns(&session),
            vec![
                Turn {
                    index: 0,
                    prompt: "First question".into(),
                    reply: Some("Answer Use this crate.".into()),
                },
                Turn {
                    index: 4,
                    prompt: "Second question".into(),
                    reply: None,
                },
            ]
        );
    }

    #[test]
    fn queued_messages_have_no_turn_yet() {
        let session = crate::chat_view::pending_tray::tests::queued_session();

        let indices = turns(&session)
            .iter()
            .map(|turn| turn.index)
            .collect::<Vec<_>>();

        assert_eq!(indices, vec![0], "messages 3 and 4 still wait in the tray");
    }

    #[test]
    fn previews_drop_code_fences_and_cut_long_text() {
        let session = conversation(&[(
            "Assistant",
            "```rust\nfn main() {}\n```\n> quoted",
            "Complete",
        )]);

        assert_eq!(
            preview(&session.messages[0], 100).as_deref(),
            Some("fn main() {} quoted")
        );
        assert_eq!(
            preview(&session.messages[0], 7).as_deref(),
            Some("fn main…")
        );
    }

    #[test]
    fn previews_skip_attached_text() {
        let typed = halfstep_core::compose_message([("notes.md", "# Long")], "Sum it up");
        let attached_only = halfstep_core::compose_message([("notes.md", "# Long")], "");
        let session = conversation(&[
            ("User", typed.as_str(), "Complete"),
            ("User", attached_only.as_str(), "Complete"),
        ]);

        assert_eq!(
            preview(&session.messages[0], 100).as_deref(),
            Some("Sum it up")
        );
        assert_eq!(
            preview(&session.messages[1], 100).as_deref(),
            Some("notes.md")
        );
    }

    #[test]
    fn a_turn_is_in_view_when_its_message_or_a_reply_is() {
        let turns = turns(&long_conversation(3));

        assert_eq!(
            turns_in_view(&turns, &BTreeSet::from([3])),
            vec![false, true, false],
            "only the second reply shows"
        );
        assert_eq!(
            turns_in_view(&turns, &BTreeSet::from([1, 2])),
            vec![true, true, false]
        );
        assert_eq!(
            turns_in_view(&turns, &BTreeSet::from([5])),
            vec![false, false, true]
        );
    }

    #[test]
    fn ticks_pack_closer_instead_of_growing_past_the_cap() {
        let metrics = UiMetrics::default();

        assert_eq!(pitch(metrics, 4), metrics.spacing(12.));
        assert_eq!(pitch(metrics, 80), MAX_RAIL_HEIGHT / 80.);
        assert_eq!(pitch(metrics, 10_000), MIN_PITCH);
    }

    #[gpui::test]
    fn the_rail_waits_until_the_conversation_scrolls(cx: &mut TestAppContext) {
        init(cx);
        let (mut window_cx, _) = open(long_conversation(1), 1200., cx);
        assert!(window_cx.debug_bounds("conversation-outline").is_none());

        let (mut window_cx, _) = open(
            conversation(&[
                ("User", "One", "Complete"),
                ("Assistant", "Short", "Complete"),
                ("User", "Two", "Complete"),
                ("Assistant", "Short", "Complete"),
            ]),
            1200.,
            cx,
        );
        assert!(
            window_cx.debug_bounds("conversation-outline").is_none(),
            "a conversation that fits needs no rail"
        );
    }

    #[test]
    fn only_a_rail_behind_its_rows_asks_for_a_frame() {
        let mut rows = VisibleRows {
            drawn: BTreeSet::from([1, 2]),
            ..VisibleRows::default()
        };
        assert!(!rows.wants_frame(true), "no rail while there is one turn");

        rows.rail = Rail::Waiting;
        assert!(!rows.wants_frame(false), "a conversation that fits");
        assert!(rows.wants_frame(true), "the transcript began to scroll");

        rows.rail = Rail::Shown(BTreeSet::from([1, 2]));
        assert!(!rows.wants_frame(true), "the rail matches its rows");

        rows.rail = Rail::Shown(BTreeSet::from([2, 3]));
        assert!(rows.wants_frame(true), "other rows came into view");
    }

    /// Whether the view would draw again after the frame it last drew.
    fn wants_frame(window_cx: &VisualTestContext, view: &gpui_kit::Entity<ChatView>) -> bool {
        view.read_with(window_cx, |chat, cx| {
            let scrolls = transcript_scrolls(chat.scroller.read(cx));

            chat.outline.rows.borrow().wants_frame(scrolls)
        })
    }

    #[gpui::test]
    fn a_settled_conversation_asks_for_no_more_frames(cx: &mut TestAppContext) {
        init(cx);

        let (window_cx, view) = open(long_conversation(1), 1200., cx);
        assert!(!wants_frame(&window_cx, &view), "one turn has no rail");

        let (window_cx, view) = open(
            conversation(&[
                ("User", "One", "Complete"),
                ("Assistant", "Short", "Complete"),
                ("User", "Two", "Complete"),
                ("Assistant", "Short", "Complete"),
            ]),
            1200.,
            cx,
        );
        assert!(
            !wants_frame(&window_cx, &view),
            "a conversation that fits has no rail"
        );

        let (mut window_cx, view) = open(long_conversation(6), 600., cx);
        assert!(window_cx.debug_bounds("conversation-outline").is_some());
        assert!(!wants_frame(&window_cx, &view), "the rail caught up");
    }

    #[gpui::test]
    fn clicking_a_tick_scrolls_its_message_to_the_top_and_records_the_rows_in_view(
        cx: &mut TestAppContext,
    ) {
        init(cx);
        let (mut window_cx, view) = open(long_conversation(6), 600., cx);
        let drawn = |window_cx: &VisualTestContext| {
            view.read_with(window_cx, |chat, _| {
                chat.outline.rows.borrow().drawn.clone()
            })
        };

        let following = drawn(&window_cx);
        assert!(following.contains(&11), "following new text: {following:?}");
        assert!(
            !following.contains(&0),
            "the first turn is far above: {following:?}"
        );

        let tick = window_cx
            .debug_bounds("outline-tick-1")
            .expect("one tick per turn");
        assert!(window_cx.debug_bounds("outline-tick-5").is_some());
        assert!(window_cx.debug_bounds("outline-tick-6").is_none());

        window_cx.simulate_click(tick.center(), Modifiers::default());
        draw(&mut window_cx);

        view.read_with(&window_cx, |chat, cx| {
            let scroller = chat.scroller.read(cx);
            assert_eq!(scroller.logical_scroll_top().item_ix, 2);
            assert!(!scroller.is_following_tail());
        });
        let jumped = drawn(&window_cx);
        assert!(jumped.contains(&2), "jumped to the second turn: {jumped:?}");
        assert!(!jumped.contains(&11));
    }

    #[gpui::test]
    fn the_keyboard_chooses_a_tick_and_goes_to_its_turn(cx: &mut TestAppContext) {
        init(cx);
        let (mut window_cx, view) = open(long_conversation(6), 600., cx);
        let rail_focused = |window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| view.read(cx).outline.focus.is_focused(window))
        };

        let mut stops = 0;
        while !rail_focused(&mut window_cx) {
            assert!(stops < 50, "Tab never reached the rail");
            window_cx.update(|window, cx| window.focus_next(cx));
            draw(&mut window_cx);
            stops += 1;
        }

        window_cx.simulate_keystrokes("end up up");
        draw(&mut window_cx);
        view.read_with(&window_cx, |chat, _| {
            assert_eq!(chat.outline.cursor, Some(3));
        });

        window_cx.simulate_keystrokes("home down enter");
        draw(&mut window_cx);
        view.read_with(&window_cx, |chat, cx| {
            assert_eq!(chat.scroller.read(cx).logical_scroll_top().item_ix, 2);
        });
        assert!(rail_focused(&mut window_cx), "going to a turn keeps focus");
    }

    #[gpui::test]
    fn a_kept_preview_follows_a_reply_as_it_streams(cx: &mut TestAppContext) {
        init(cx);
        let streaming = |reply: &str| {
            conversation(&[
                ("User", "Question", "Complete"),
                ("Assistant", reply, "Streaming"),
            ])
        };
        let (mut window_cx, view) = open(streaming("First words"), 600., cx);
        let reply = |window_cx: &mut VisualTestContext| {
            view.read_with(window_cx, |chat, _| {
                let session = chat.snapshot.as_ref().expect("open conversation");

                super::turns(session, |index, message, limit| {
                    chat.preview(index, message, limit)
                })[0]
                    .reply
                    .clone()
            })
        };
        assert_eq!(reply(&mut window_cx).as_deref(), Some("First words"));

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.apply_snapshot(streaming("First words and more"), cx)
            })
        });

        assert_eq!(
            reply(&mut window_cx).as_deref(),
            Some("First words and more")
        );
    }

    #[test]
    fn previews_stop_at_their_limit_and_mark_the_cut() {
        let long = "word ".repeat(10_000);
        let session = conversation(&[("User", long.as_str(), "Complete")]);

        assert_eq!(
            preview(&session.messages[0], 9).as_deref(),
            Some("word word…")
        );
        assert_eq!(
            preview(&session.messages[0], 100_000).map(|text| text.len()),
            Some(long.trim_end().len())
        );
    }

    #[gpui::test]
    fn the_rail_stays_while_the_list_moves_past_its_end(cx: &mut TestAppContext) {
        init(cx);
        let (mut window_cx, view) = open(long_conversation(6), 600., cx);
        assert!(window_cx.debug_bounds("conversation-outline").is_some());

        // A jump or a bounce at the end leaves the list past its last row until it
        // next lays out, when its position reads as not scrolled at all.
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.scroller
                    .update(cx, |scroller, cx| scroller.scroll_to_end(cx))
            })
        });
        window_cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(
            window_cx.debug_bounds("conversation-outline").is_some(),
            "the rail does not flicker out"
        );
    }

    #[gpui::test]
    fn hovering_a_tick_previews_its_turn_beside_the_rail(cx: &mut TestAppContext) {
        init(cx);
        let (mut window_cx, _) = open(long_conversation(6), 600., cx);
        let tick = window_cx
            .debug_bounds("outline-tick-3")
            .expect("one tick per turn");

        window_cx.simulate_mouse_move(tick.center(), None, Modifiers::default());
        draw(&mut window_cx);
        assert!(
            window_cx.debug_bounds("outline-card").is_none(),
            "passing over the rail opens nothing"
        );

        window_cx.executor().advance_clock(HOVER_DELAY * 2);
        window_cx.run_until_parked();
        draw(&mut window_cx);

        let card = window_cx
            .debug_bounds("outline-card")
            .expect("the hovered turn's preview opens");
        assert!(
            card.right() <= tick.left(),
            "the card opens beside the rail, toward the text"
        );
    }
}
