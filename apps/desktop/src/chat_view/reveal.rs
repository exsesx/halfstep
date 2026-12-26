//! Paces a streaming reply so it appears at a steady rate instead of in network-sized
//! bursts.
//!
//! The provider delivers text in uneven chunks. The chat view keeps what it has shown
//! behind what it has received and releases whole words on a fixed tick, fast enough
//! that the backlog drains within [`CATCH_UP`]. Releases also stop short of Markdown
//! that would change shape once more text arrives (a lone `-` that turns the line above
//! into a heading, an unclosed `**`, a table header without its delimiter row), so
//! earlier text never re-lays out mid-stream. A Mermaid diagram or a `ui` view is held whole
//! until its fence closes, since half of one draws something else or nothing; the view
//! shows a [`HeldBlock`] placeholder meanwhile. Everything is released once the reply stops
//! streaming.

use std::time::Duration;

use crate::code_blocks::{is_mermaid, is_reply_ui};

/// How often held text is released. Matches the text view's own fade repaint interval,
/// so a release and a fade step usually land in the same frame.
pub(super) const TICK: Duration = Duration::from_millis(33);

/// The time constant of the backlog: each tick releases the share of it that would
/// drain it in this long, so shown text trails received text by about this much.
const CATCH_UP: Duration = Duration::from_millis(300);

/// The slowest release, so a small tail does not crawl out a letter at a time.
const MIN_BYTES_PER_SECOND: f64 = 160.;

/// A run without whitespace longer than this (CJK, a long URL) is released by
/// characters rather than held for a word boundary.
const WORD_LIMIT: usize = 32;

/// An unclosed inline span longer than this is shown as is rather than held further.
const INLINE_HOLD_LIMIT: usize = 96;

/// A block held back whole while it streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeldBlock {
    Diagram,
    ReplyUi,
}

impl HeldBlock {
    /// The block a fence of this language draws, if it is one held whole.
    fn in_fence(language: &str) -> Option<Self> {
        if is_mermaid(language) {
            Some(Self::Diagram)
        } else if is_reply_ui(language) {
            Some(Self::ReplyUi)
        } else {
            None
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Diagram => "Drawing a diagram…",
            Self::ReplyUi => "Preparing a preview…",
        }
    }
}

/// The held block that text after `shown` starts with, which is what the reply is waiting
/// on when nothing more can be released.
pub(super) fn held_block(received: &str, shown: usize) -> Option<HeldBlock> {
    let rest = received.get(shown..)?;
    let (line, _) = rest.split_once('\n')?;

    fence_info(line.trim_start()).and_then(HeldBlock::in_fence)
}

/// Where shown text should end after `elapsed`, together with `stable_end(target, streaming)`,
/// so callers do not recompute `stable_end` on the same tick.
pub(super) fn advance(
    target: &str,
    shown: usize,
    streaming: bool,
    elapsed: Duration,
) -> (usize, usize) {
    let stable = stable_end(target, streaming);
    if stable <= shown {
        return (shown, stable);
    }

    let backlog = (stable - shown) as f64;
    let seconds = elapsed.as_secs_f64();
    let budget = (backlog * seconds / CATCH_UP.as_secs_f64())
        .max(MIN_BYTES_PER_SECOND * seconds)
        .ceil() as usize;
    let mut cut = target.floor_char_boundary((shown + budget.max(1)).min(stable));
    if cut <= shown {
        cut = target.ceil_char_boundary(shown + 1).min(stable);
    }

    // Scan fences incrementally as `end` advances through `target`, avoiding repeated
    // byte-0 rescans when releasing a multi-line diagram or table in one tick.
    let mut fence_scan = FenceScan::default();
    let mut end = word_end(target, cut, stable);
    loop {
        let settled = stable_end_with_scan(&target[..end], true, &mut fence_scan);
        if settled > shown {
            return (settled, stable);
        }
        if end >= stable {
            return (stable, stable);
        }
        end = if held_block(target, settled).is_some() {
            target[end..stable]
                .find('\n')
                .map_or(stable, |newline| end + newline + 1)
        } else {
            word_end(target, target.ceil_char_boundary(end + 1), stable)
        };
    }
}

/// Where shown text should end after `elapsed`, given that `shown` bytes of `target`
/// are already on screen. Never less than `shown`.
#[cfg(test)]
pub(super) fn next_end(target: &str, shown: usize, streaming: bool, elapsed: Duration) -> usize {
    advance(target, shown, streaming, elapsed).0
}

#[derive(Default)]
struct FenceScan<'a> {
    offset: usize,
    open: Option<(usize, &'a str)>,
}

impl<'a> FenceScan<'a> {
    fn open_at(&mut self, text: &'a str, limit: usize) -> Option<(usize, &'a str)> {
        if limit < self.offset {
            self.offset = 0;
            self.open = None;
        }
        for line in text[self.offset..limit].split_inclusive('\n') {
            if let Some(info) = fence_info(line.trim_start()) {
                self.open = match self.open {
                    Some(_) => None,
                    None => Some((self.offset, info)),
                };
            }
            self.offset += line.len();
        }

        self.open
    }
}

/// The furthest byte of `target` that can be shown without a Markdown construct
/// changing shape when the next text arrives. All of it once streaming has ended.
pub(super) fn stable_end(target: &str, streaming: bool) -> usize {
    stable_end_with_scan(target, streaming, &mut FenceScan::default())
}

fn stable_end_with_scan<'a>(target: &'a str, streaming: bool, fences: &mut FenceScan<'a>) -> usize {
    if !streaming {
        return target.len();
    }

    let mut end = target.len();

    // A word still being written could wrap differently or turn out to be markup.
    if target
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
    {
        let word_start = target
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(index, c)| index + c.len_utf8());
        if end - word_start <= WORD_LIMIT {
            end = word_start;
        }
    }

    let line_start = line_start(target, end);
    let line = &target[line_start..end];

    if let Some((fence_start, info)) = fences.open_at(target, line_start) {
        if HeldBlock::in_fence(info).is_some() {
            return fence_start;
        }

        // A closing fence still arriving would show as a stray backtick line.
        let marker = line.trim();
        if !marker.is_empty()
            && (marker.chars().all(|c| c == '`') || marker.chars().all(|c| c == '~'))
        {
            return line_start;
        }

        return end;
    }

    // `-` under a paragraph is a heading until `- item` makes it a list; `#` alone is an
    // empty heading; `1` becomes a list once `. ` follows. Wait for the line's content.
    if is_block_markers(line) {
        end = line_start;
    } else if line.trim_start().starts_with('|') {
        // Table rows appear whole.
        end = line_start;
    }

    if end == line_start {
        return held_table_header(target, line_start).unwrap_or(end);
    }

    match unclosed_inline(&target[line_start..end]) {
        Some(open) if end - (line_start + open) <= INLINE_HOLD_LIMIT => line_start + open,
        _ => end,
    }
}

/// Extends `end` to the end of the word it falls in, with the whitespace after it, but
/// never past `limit`.
fn word_end(target: &str, end: usize, limit: usize) -> usize {
    let at_boundary = target[..end]
        .chars()
        .next_back()
        .is_none_or(char::is_whitespace);
    if at_boundary || end >= limit {
        return end;
    }

    let rest = &target[end..limit];
    let Some(space) = rest.find(char::is_whitespace) else {
        return if rest.len() <= WORD_LIMIT { limit } else { end };
    };
    if space > WORD_LIMIT {
        return end;
    }
    let after_space = rest[space..]
        .find(|c: char| !c.is_whitespace())
        .map_or(rest.len(), |offset| space + offset);

    end + after_space
}

fn line_start(text: &str, end: usize) -> usize {
    text[..end].rfind('\n').map_or(0, |index| index + 1)
}

/// The language of a fence line, empty when it names none; `None` for other lines.
fn fence_info(line: &str) -> Option<&str> {
    let info = line
        .strip_prefix("```")
        .or_else(|| line.strip_prefix("~~~"))?;

    Some(
        info.trim_start_matches(['`', '~'])
            .split_whitespace()
            .next()
            .unwrap_or(""),
    )
}

/// Whether a line holds only block syntax so far: list, heading, quote, rule, table,
/// fence, or setext markers, with no content yet.
fn is_block_markers(line: &str) -> bool {
    let line = line.trim();

    !line.is_empty()
        && line.chars().all(|c| {
            c.is_ascii_digit()
                || c.is_whitespace()
                || matches!(
                    c,
                    '-' | '='
                        | '*'
                        | '_'
                        | '#'
                        | '>'
                        | '+'
                        | '|'
                        | ':'
                        | '`'
                        | '~'
                        | '.'
                        | ')'
                        | '['
                        | ']'
                )
        })
}

/// With shown text ending at `line_start`, a first table row is held until its
/// delimiter row arrives, since that row turns it from a paragraph into a header.
fn held_table_header(target: &str, line_start: usize) -> Option<usize> {
    let header_end = line_start.checked_sub(1)?;
    let header_start = self::line_start(target, header_end);
    let header = target[header_start..header_end].trim_start();
    if !header.starts_with('|') {
        return None;
    }

    let before = header_start
        .checked_sub(1)
        .map(|previous_end| &target[self::line_start(target, previous_end)..previous_end]);
    let continues_table = before.is_some_and(|line| line.trim_start().starts_with('|'));

    (!continues_table).then_some(header_start)
}

/// The byte offset of the first inline span in `line` that is opened but not closed:
/// `**`, `~~`, a backtick code span, or a link whose label or URL is unfinished.
fn unclosed_inline(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut code: Option<(usize, usize)> = None;
    let mut strong: Option<usize> = None;
    let mut strike: Option<usize> = None;
    let mut link: Option<usize> = None;
    let mut in_url = false;
    let mut index = 0;

    while index < bytes.len() {
        let byte = bytes[index];
        let run = bytes[index..].iter().take_while(|b| **b == byte).count();

        match byte {
            b'`' => {
                code = match code {
                    Some((_, open_run)) if open_run == run => None,
                    None => Some((index, run)),
                    open => open,
                };
                index += run;
                continue;
            }
            _ if code.is_some() => {}
            b'*' if run >= 2 => {
                strong = if strong.is_some() { None } else { Some(index) };
            }
            b'~' if run >= 2 => {
                strike = if strike.is_some() { None } else { Some(index) };
            }
            b'[' if link.is_none() => link = Some(index),
            b']' if link.is_some() && !in_url => {
                if bytes.get(index + 1) == Some(&b'(') {
                    in_url = true;
                } else {
                    link = None;
                }
            }
            b')' if in_url => {
                in_url = false;
                link = None;
            }
            _ => {}
        }
        index += run;
    }

    [code.map(|(open, _)| open), strong, strike, link]
        .into_iter()
        .flatten()
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a reader sees once `received` has arrived and the pacer caught up.
    fn settled(received: &str) -> &str {
        &received[..stable_end(received, true)]
    }

    #[test]
    fn block_markers_wait_for_their_content() {
        assert_eq!(settled("Hello there\n-"), "Hello there\n");
        assert_eq!(settled("Hello there\n- "), "Hello there\n");
        assert_eq!(settled("Hello there\n- item "), "Hello there\n- item ");
        assert_eq!(settled("Para\n\n#"), "Para\n\n");
        assert_eq!(settled("Para\n\n## "), "Para\n\n");
        assert_eq!(settled("Para\n\n1"), "Para\n\n");
        assert_eq!(settled("Para\n\n1. "), "Para\n\n");
        assert_eq!(settled("Para\n\n> "), "Para\n\n");
        assert_eq!(settled("Para\n\n- [ ] "), "Para\n\n");
        assert_eq!(settled("Para\n\n---\n"), "Para\n\n---\n");
    }

    #[test]
    fn a_partial_word_waits_for_its_end_unless_it_runs_long() {
        let cjk = "这是一个没有空格的很长的句子用来测试流式输出是否会一直等待单词结束的情况";

        assert_eq!(settled("Streaming tok"), "Streaming ");
        assert_eq!(settled("Streaming tokens "), "Streaming tokens ");
        assert_eq!(settled(cjk), cjk, "a long run without spaces is not held");
    }

    #[test]
    fn unclosed_inline_spans_wait_until_they_close_or_run_long() {
        let long = format!("Some **{} ", "word ".repeat(30));

        assert_eq!(settled("Some **bold "), "Some ");
        assert_eq!(settled("Some **bold** text "), "Some **bold** text ");
        assert_eq!(settled("Some `code "), "Some ");
        assert_eq!(settled("Some `code` text "), "Some `code` text ");
        assert_eq!(settled("See [the docs](https://exa"), "See ");
        assert_eq!(
            settled("See [the docs](https://example.com) now "),
            "See [the docs](https://example.com) now "
        );
        assert_eq!(settled("Array [1] here "), "Array [1] here ");
        assert_eq!(settled("Use `**` for bold "), "Use `**` for bold ");
        assert_eq!(settled(&long), long);
    }

    #[test]
    fn tables_appear_header_with_delimiter_then_row_by_row() {
        assert_eq!(settled("Intro\n\n| a | b |"), "Intro\n\n");
        assert_eq!(settled("Intro\n\n| a | b |\n"), "Intro\n\n");
        assert_eq!(settled("Intro\n\n| a | b |\n|---|--"), "Intro\n\n");
        assert_eq!(
            settled("Intro\n\n| a | b |\n|---|---|\n"),
            "Intro\n\n| a | b |\n|---|---|\n"
        );
        assert_eq!(
            settled("Intro\n\n| a | b |\n|---|---|\n| 1 | 2"),
            "Intro\n\n| a | b |\n|---|---|\n"
        );
        assert_eq!(
            settled("Intro\n\n| a | b |\n|---|---|\n| 1 | 2 |\n"),
            "Intro\n\n| a | b |\n|---|---|\n| 1 | 2 |\n"
        );
    }

    #[test]
    fn a_mermaid_fence_is_held_whole_until_it_closes() {
        let intro = "Here it is:\n\n";

        for partial in [
            "```mermaid",
            "```mermaid\n",
            "```mermaid\nflowchart TD\n  A --> B",
            "```mermaid\nflowchart TD\n  A --> B\n```",
            "~~~ mmd\nflowchart TD\n",
        ] {
            assert_eq!(settled(&format!("{intro}{partial}")), intro, "{partial:?}");
        }

        let closed = format!("{intro}```mermaid\nflowchart TD\n  A --> B\n```\n");
        assert_eq!(settled(&closed), closed);
    }

    #[test]
    fn a_ui_fence_is_held_whole_until_it_closes() {
        let intro = "Here it is:\n\n";

        for partial in [
            "```ui",
            "```ui\n",
            "```ui\n{\"type\": \"bar\",\n",
            "~~~ UI\n{}\n",
        ] {
            assert_eq!(settled(&format!("{intro}{partial}")), intro, "{partial:?}");
        }

        let closed = format!("{intro}```ui\n{{}}\n```\n");
        assert_eq!(settled(&closed), closed);
        assert_eq!(
            held_block(&closed, intro.len()),
            Some(HeldBlock::ReplyUi),
            "named apart from a diagram"
        );
    }

    #[test]
    fn other_fences_still_stream_and_pipes_inside_them_are_code() {
        let rust = "Text\n\n```rust\nlet x = 1;\n";
        assert_eq!(settled(rust), rust);

        let pipes = "Text\n\n```\n| a | b |\n|---|---|\n";
        assert_eq!(settled(pipes), pipes);
    }

    #[test]
    fn held_block_names_the_diagram_the_unreleased_text_starts_with() {
        let diagram = "Intro\n\n```mermaid\nflowchart TD\n";
        let shown = "Intro\n\n".len();

        assert_eq!(held_block(diagram, shown), Some(HeldBlock::Diagram));
        assert_eq!(held_block("Intro\n\n```rust\nfn", shown), None);
        assert_eq!(held_block("Intro\n\n```mermaid", shown), None);
        assert_eq!(held_block("Intro\n\n| a | b |\n", shown), None);
        assert_eq!(held_block("Intro\n\nMore text", shown), None);
        assert_eq!(held_block(diagram, diagram.len()), None);
    }

    #[test]
    fn a_finished_diagram_is_released_in_one_tick() {
        let intro = "Intro\n\n";
        let target = format!(
            "{intro}```mermaid\nflowchart TD\n{}```\n\nAfter ",
            "  A --> B\n".repeat(40)
        );
        let fence_end = target.len() - "\nAfter ".len();
        let next = next_end(&target, intro.len(), true, TICK);

        assert!(next >= fence_end, "released up to {next}");
    }

    #[test]
    fn a_closing_fence_appears_whole_and_code_is_not_held_for_inline_markup() {
        let open = "Text\n\n```rust\nlet s = \"**\";\n";

        assert_eq!(settled(open), open);
        assert_eq!(settled(&format!("{open}``")), open);
        assert_eq!(settled(&format!("{open}```\n")), format!("{open}```\n"));
    }

    #[test]
    fn releases_whole_words_at_a_steady_rate_and_never_go_back() {
        let target = "one two three four five six seven eight nine ten ".repeat(4);
        let mut shown = 0;
        let mut ticks = 0;

        while shown < target.len() {
            let next = next_end(&target, shown, true, TICK);

            assert!(next > shown, "each tick with a backlog releases something");
            assert!(
                target[..next].ends_with(' '),
                "releases end on a word boundary: {:?}",
                &target[..next]
            );
            shown = next;
            ticks += 1;
        }

        let drained_in = TICK * ticks;
        assert!(
            drained_in >= CATCH_UP && drained_in <= CATCH_UP * 4,
            "a 200-byte burst drains over a few hundred milliseconds, took {drained_in:?}"
        );
    }

    #[test]
    fn a_late_tick_releases_proportionally_more() {
        let target = "word ".repeat(200);
        let on_time = next_end(&target, 0, true, TICK);
        let late = next_end(&target, 0, true, TICK * 3);

        assert!(late > on_time * 2);
    }

    #[test]
    fn a_small_tail_still_drains_after_the_stream_ends() {
        let target = "Done.";
        let mut shown = 0;
        let mut ticks = 0;

        while shown < target.len() {
            shown = next_end(target, shown, false, TICK);
            ticks += 1;
        }

        assert!(ticks <= 2, "a few bytes take at most a couple of ticks");
    }

    #[test]
    fn multibyte_text_is_cut_on_character_boundaries() {
        let target = "Ünïcödé façade naïve café ".repeat(3);
        let mut shown = 0;

        while shown < target.len() {
            shown = next_end(&target, shown, true, Duration::from_millis(1));
            assert!(target.is_char_boundary(shown));
        }
    }
}

#[cfg(test)]
mod view_tests {
    use gpui_kit::{
        Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px,
        size,
    };
    use halfstep_core::{EngineEvent, MessageStatus, SessionSnapshot};

    use super::TICK;
    use crate::{
        appearance::UiMetrics,
        chat_view::{ChatView, alignment_tests::fixture_with},
    };

    const RUN: &str = "00000000-0000-0000-0000-000000000004";

    /// A question and a reply that has just started streaming.
    fn streaming_session() -> SessionSnapshot {
        crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Streaming fixture",
            "messages": [
                {
                    "id": "00000000-0000-0000-0000-000000000002",
                    "role": "User",
                    "content": "Explain it.",
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": null
                },
                {
                    "id": "00000000-0000-0000-0000-000000000003",
                    "role": "Assistant",
                    "content": "",
                    "status": "Streaming",
                    "created_at_ms": 0,
                    "run_id": RUN
                }
            ],
        }))
    }

    pub(super) fn open(
        cx: &mut TestAppContext,
        height: f32,
    ) -> (VisualTestContext, Entity<ChatView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(height))), |window, cx| {
                let mut chat = fixture_with(streaming_session(), window, cx);
                // The fixture shows content as is; this reply is still arriving.
                chat.message_views[1].revealing = true;
                chat
            });

        (VisualTestContext::from_window(window, cx), view)
    }

    pub(super) fn draw(window_cx: &mut VisualTestContext) {
        for _ in 0..3 {
            draw_once(window_cx);
        }
    }

    fn draw_once(window_cx: &mut VisualTestContext) {
        window_cx.update(|window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        });
    }

    /// Delivers `content` for the reply in one snapshot, as a burst from the provider.
    pub(super) fn receive(
        window_cx: &mut VisualTestContext,
        view: &Entity<ChatView>,
        content: &str,
        status: MessageStatus,
    ) {
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let mut session = chat.snapshot.clone().expect("fixture session");
                session.messages[1].content = content.to_owned();
                session.messages[1].status = status;
                chat.apply_snapshot(session, cx);
            })
        });
    }

    /// Delivers streamed `text` that follows `from` bytes of the reply.
    fn stream(window_cx: &mut VisualTestContext, view: &Entity<ChatView>, from: usize, text: &str) {
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let session = chat.snapshot.as_ref().expect("fixture session").id;
                let event = EngineEvent::ReplyStreamed {
                    session,
                    run: serde_json::from_value(serde_json::json!(RUN)).expect("run id"),
                    from,
                    text: text.to_owned(),
                };
                chat.handle_event(event, cx);
            })
        });
    }

    /// Lets Kit's "Jump to latest" finish fading in or out.
    fn settle_jump_button(window_cx: &mut VisualTestContext) {
        window_cx
            .executor()
            .advance_clock(std::time::Duration::from_millis(400));
        window_cx.run_until_parked();
        draw(window_cx);
    }

    fn tick(window_cx: &mut VisualTestContext) {
        window_cx.executor().advance_clock(TICK);
        window_cx.run_until_parked();
        draw(window_cx);
    }

    fn shown(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> String {
        view.read_with(window_cx, |chat, _| chat.message_views[1].content.clone())
    }

    fn rendered(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> String {
        let text = view.read_with(window_cx, |chat, _| {
            chat.message_views[1]
                .text
                .get()
                .cloned()
                .expect("the reply was drawn")
        });

        text.read_with(window_cx, |state, _| {
            state.rendered_text().as_str().to_owned()
        })
    }

    #[gpui::test]
    fn thinking_sits_where_the_first_line_appears(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 800.);
        // Let the first frames settle, so only the reply's own change is measured.
        for _ in 0..10 {
            tick(&mut window_cx);
        }
        let thinking = window_cx
            .debug_bounds("message-1-thinking")
            .expect("thinking status shown");
        let thinking_row = window_cx.debug_bounds("message-1").expect("reply row");

        receive(&mut window_cx, &view, "Done. ", MessageStatus::Streaming);
        for _ in 0..10 {
            tick(&mut window_cx);
        }
        assert_eq!(rendered(&mut window_cx, &view).trim_end(), "Done.");
        let reply = window_cx
            .debug_bounds("message-1-body")
            .expect("reply laid out");

        assert_eq!(thinking.origin, reply.origin, "no jump when text arrives");
        // A taller row would push the transcript up while it follows the reply.
        let reply_row = window_cx.debug_bounds("message-1").expect("reply row");
        assert_eq!(
            thinking_row.size, reply_row.size,
            "the row keeps its height"
        );
    }

    #[gpui::test]
    fn a_burst_is_released_word_by_word_and_the_ticker_stops_when_done(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 1200.);
        let reply = "Streaming replies should feel calm and steady, word after word. ".repeat(3);
        draw(&mut window_cx);

        receive(&mut window_cx, &view, &reply, MessageStatus::Streaming);
        draw(&mut window_cx);

        assert_eq!(
            shown(&mut window_cx, &view),
            "",
            "nothing pops in with the burst"
        );

        let mut previous = String::new();
        let mut ticks = 0;
        while shown(&mut window_cx, &view).len() < reply.len() {
            tick(&mut window_cx);
            let now = shown(&mut window_cx, &view);

            assert!(now.starts_with(&previous) && now.len() > previous.len());
            assert!(now.ends_with(' '), "released on a word boundary: {now:?}");
            previous = now;
            ticks += 1;
            assert!(ticks < 60, "the burst drains within two seconds");
        }
        assert!(
            ticks > 3,
            "a burst is spread over several ticks, took {ticks}"
        );

        receive(&mut window_cx, &view, &reply, MessageStatus::Complete);
        tick(&mut window_cx);

        view.read_with(&window_cx, |chat, _| {
            assert!(!chat.message_views[1].revealing);
            assert!(
                chat.reveal_task.is_none(),
                "no timer runs once everything is shown"
            );
        });
    }

    #[gpui::test]
    fn streamed_text_is_paced_in_and_text_already_held_is_skipped(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 1200.);
        draw(&mut window_cx);

        stream(&mut window_cx, &view, 0, "Streaming replies ");
        stream(&mut window_cx, &view, 0, "Streaming replies ");
        stream(&mut window_cx, &view, 10, "replies feel calm. ");
        draw(&mut window_cx);

        let reply = "Streaming replies feel calm. ";
        view.read_with(&window_cx, |chat, _| {
            let session = chat.snapshot.as_ref().expect("fixture session");
            assert_eq!(
                session.messages[1].content, reply,
                "overlap is appended once"
            );
            assert!(chat.message_views[1].revealing);
        });
        assert_eq!(shown(&mut window_cx, &view), "", "paced like a snapshot");

        let mut ticks = 0;
        while shown(&mut window_cx, &view) != reply {
            tick(&mut window_cx);
            ticks += 1;
            assert!(ticks < 60, "the text drains");
        }
    }

    #[gpui::test]
    fn a_finished_reply_drains_and_stop_shows_everything_at_once(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 1200.);
        let reply = "One two three four five six seven eight nine ten. ".repeat(4);
        draw(&mut window_cx);

        receive(&mut window_cx, &view, &reply, MessageStatus::Complete);
        for _ in 0..60 {
            tick(&mut window_cx);
        }

        assert_eq!(
            shown(&mut window_cx, &view),
            reply,
            "the tail drains after Complete"
        );

        let (mut window_cx, view) = open(cx, 1200.);
        draw(&mut window_cx);
        receive(&mut window_cx, &view, &reply, MessageStatus::Streaming);
        tick(&mut window_cx);
        assert!(shown(&mut window_cx, &view).len() < reply.len());

        receive(&mut window_cx, &view, &reply, MessageStatus::Interrupted);

        assert_eq!(
            shown(&mut window_cx, &view),
            reply,
            "Stop shows what arrived"
        );
    }

    #[gpui::test]
    fn a_reply_stopped_inside_a_citation_group_shows_the_group(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 1200.);
        let reply = "Text ([a.com](https://a.com/x), ";
        let displayed = |window_cx: &mut VisualTestContext| {
            view.read_with(window_cx, |chat, _| chat.message_views[1].displayed.clone())
        };
        draw(&mut window_cx);

        receive(&mut window_cx, &view, reply, MessageStatus::Streaming);
        let mut ticks = 0;
        while shown(&mut window_cx, &view) != reply {
            tick(&mut window_cx);
            ticks += 1;
            assert!(ticks < 60, "the text drains");
        }
        assert_eq!(
            displayed(&mut window_cx),
            "Text ",
            "held while more may come"
        );

        receive(&mut window_cx, &view, reply, MessageStatus::Interrupted);

        assert_eq!(displayed(&mut window_cx), reply, "nothing more is coming");
    }

    #[gpui::test]
    fn paced_markdown_only_ever_extends_what_was_rendered(cx: &mut TestAppContext) {
        // Each stream once flashed raw markup or changed an earlier line's shape.
        let streams: &[&[&str]] = &[
            &["Hello there\n", "-", " item\n- second "],
            &[
                "Some **bo",
                "ld** text and `co",
                "de` and [a link](https://exa",
                "mple.com) done ",
            ],
            &["Intro\n\n| a | b |\n", "|---|---|\n", "| 1 | 2 |\n"],
            &["Para\n\n", "#", " Title\n\n", "1", ". item "],
            &["Text\n\n```rust\nfn main() {}\n``", "`\n\nAfter "],
        ];

        for chunks in streams {
            let (mut window_cx, view) = open(cx, 1200.);
            draw(&mut window_cx);
            let mut received = String::new();
            let mut previous = String::new();

            for (index, chunk) in chunks.iter().enumerate() {
                received.push_str(chunk);
                let status = if index + 1 == chunks.len() {
                    MessageStatus::Complete
                } else {
                    MessageStatus::Streaming
                };
                receive(&mut window_cx, &view, &received, status);

                for _ in 0..20 {
                    tick(&mut window_cx);
                    let now = rendered(&mut window_cx, &view);

                    assert!(
                        now.starts_with(previous.trim_end()),
                        "{chunks:?}: {previous:?} was rewritten as {now:?}"
                    );
                    previous = now;
                }
            }
            assert_eq!(shown(&mut window_cx, &view), received);
        }
    }

    #[gpui::test]
    fn an_unfinished_diagram_shows_a_status_until_its_fence_closes(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 1200.);
        let intro = "Here is the flow:\n\n";
        let fence = "```mermaid\nflowchart TD\n  A --> B\n";
        draw(&mut window_cx);

        receive(
            &mut window_cx,
            &view,
            &format!("{intro}{fence}"),
            MessageStatus::Streaming,
        );
        for _ in 0..20 {
            tick(&mut window_cx);
        }

        assert_eq!(shown(&mut window_cx, &view), intro);
        assert!(
            window_cx.debug_bounds("message-1-held").is_some(),
            "a status stands in for the diagram"
        );

        let reply = format!("{intro}{fence}```\n\nThat is all. ");
        receive(&mut window_cx, &view, &reply, MessageStatus::Streaming);
        tick(&mut window_cx);

        assert!(
            shown(&mut window_cx, &view).starts_with(&format!("{intro}{fence}```\n")),
            "the diagram's source is released in one go"
        );
        assert!(window_cx.debug_bounds("message-1-held").is_none());
    }

    #[gpui::test]
    fn an_unfinished_ui_fence_shows_a_status_until_it_closes_or_the_reply_stops(
        cx: &mut TestAppContext,
    ) {
        let intro = "Here are the numbers:\n\n";
        let fence = "```ui\n{\"type\":\"callout\",\"text\":\"Ready\"}\n";
        let held = |cx: &mut TestAppContext| {
            let (mut window_cx, view) = open(cx, 1200.);
            draw(&mut window_cx);
            receive(
                &mut window_cx,
                &view,
                &format!("{intro}{fence}"),
                MessageStatus::Streaming,
            );
            for _ in 0..20 {
                tick(&mut window_cx);
            }

            assert_eq!(shown(&mut window_cx, &view), intro);
            assert!(window_cx.debug_bounds("message-1-held").is_some());
            assert!(window_cx.debug_bounds("reply-ui").is_none());

            (window_cx, view)
        };

        let (mut window_cx, view) = held(cx);
        let reply = format!("{intro}{fence}```\n\nThat is all. ");
        receive(&mut window_cx, &view, &reply, MessageStatus::Streaming);
        for _ in 0..5 {
            tick(&mut window_cx);
        }
        assert!(window_cx.debug_bounds("message-1-held").is_none());
        assert!(window_cx.debug_bounds("reply-ui").is_some());

        let (mut window_cx, view) = held(cx);
        let partial = format!("{intro}```ui\n{{\"type\":");
        receive(&mut window_cx, &view, &partial, MessageStatus::Interrupted);
        for _ in 0..5 {
            tick(&mut window_cx);
        }
        assert_eq!(shown(&mut window_cx, &view), partial, "Stop releases it");
        assert!(window_cx.debug_bounds("message-1-held").is_none());
        assert!(
            window_cx.debug_bounds("reply-ui").is_none(),
            "half a spec is code"
        );
    }

    #[gpui::test]
    fn a_reader_inside_a_streaming_reply_stays_put_and_can_jump_back(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open(cx, 320.);
        let paragraph = "A long paragraph that wraps over several lines in a narrow panel. ";
        let mut reply = paragraph.repeat(12);
        draw(&mut window_cx);
        receive(&mut window_cx, &view, &reply, MessageStatus::Streaming);
        for _ in 0..60 {
            tick(&mut window_cx);
        }
        assert!(
            window_cx.debug_bounds("jump-to-latest").is_none(),
            "following the tail needs no button"
        );

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.scroller
                    .update(cx, |scroller, cx| scroller.scroll_to_item(1, cx))
            })
        });
        draw(&mut window_cx);
        // Near the top, over the transcript rather than the composer.
        let over_transcript = point(px(200.), px(72.));
        window_cx.simulate_mouse_move(over_transcript, None, Modifiers::default());
        window_cx.simulate_event(ScrollEvent {
            position: over_transcript,
            delta: ScrollDelta::Pixels(point(px(0.), px(-120.))),
            ..Default::default()
        });
        draw(&mut window_cx);
        settle_jump_button(&mut window_cx);
        let reading = view.read_with(&window_cx, |chat, cx| {
            chat.scroller.read(cx).logical_scroll_top()
        });
        assert_eq!(reading.item_ix, 1, "reading inside the reply");
        assert!(reading.offset_in_item > px(0.));
        assert!(window_cx.debug_bounds("jump-to-latest").is_some());

        reply.push_str(&paragraph.repeat(4));
        receive(&mut window_cx, &view, &reply, MessageStatus::Streaming);
        for _ in 0..30 {
            tick(&mut window_cx);
        }

        view.read_with(&window_cx, |chat, cx| {
            let scroller = chat.scroller.read(cx);
            assert_eq!(
                scroller.logical_scroll_top(),
                reading,
                "text arriving below does not move what the reader is looking at"
            );
            assert!(!scroller.is_following_tail());
        });

        receive(&mut window_cx, &view, &reply, MessageStatus::Complete);
        for _ in 0..30 {
            tick(&mut window_cx);
        }
        window_cx.simulate_mouse_move(over_transcript, None, Modifiers::default());
        window_cx.simulate_event(ScrollEvent {
            position: over_transcript,
            delta: ScrollDelta::Pixels(point(px(0.), px(-100_000.))),
            ..Default::default()
        });
        draw(&mut window_cx);
        window_cx.run_until_parked();
        draw(&mut window_cx);
        settle_jump_button(&mut window_cx);

        assert!(view.read_with(&window_cx, |chat, cx| {
            chat.scroller.read(cx).is_following_tail()
        }));
        assert!(
            window_cx.debug_bounds("jump-to-latest").is_none(),
            "the button hides once the reader is back at the bottom"
        );
    }
}
