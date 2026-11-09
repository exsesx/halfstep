//! What each Return-key chord does in the composer.
//!
//! The selected composer mode is the primary action and the other mode sits on the
//! alternate chord. Both only matter while a reply runs or messages wait; otherwise
//! every send chord simply sends. The mode is chosen in Settings; while a reply
//! runs the hint names both, so the alternate chord stays discoverable, and
//! otherwise it names only sending.

use crate::settings::{ComposerMode, SendMode};

/// A Return-key press with the modifiers that change its meaning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Chord {
    pub command: bool,
    pub shift: bool,
}

impl Chord {
    /// Every chord the composer binds or deliberately leaves to the text field.
    pub(crate) const ALL: [Self; 4] = [
        Self::new(false, false),
        Self::new(false, true),
        Self::new(true, false),
        Self::new(true, true),
    ];

    const fn new(command: bool, shift: bool) -> Self {
        Self { command, shift }
    }

    pub(crate) fn keystroke(self) -> &'static str {
        match (self.command, self.shift) {
            (false, false) => "enter",
            (false, true) => "shift-enter",
            (true, false) => "cmd-enter",
            (true, true) => "cmd-shift-enter",
        }
    }

    /// The chord as macOS glyphs, modifiers in the system order: "⇧⌘⏎".
    fn glyphs(self) -> &'static str {
        match (self.command, self.shift) {
            (false, false) => "⏎",
            (false, true) => "⇧⏎",
            (true, false) => "⌘⏎",
            (true, true) => "⇧⌘⏎",
        }
    }
}

/// One entry of the composer's key hint: a GPUI keystroke and what it does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HintItem {
    /// GPUI form, such as "cmd-shift-enter", so a keycap view can draw it.
    pub keystroke: &'static str,
    pub label: &'static str,
}

impl HintItem {
    /// The keystroke as glyphs, for plain text.
    pub(crate) fn keys_text(&self) -> &'static str {
        Chord::ALL
            .into_iter()
            .find(|chord| chord.keystroke() == self.keystroke)
            .map_or(self.keystroke, Chord::glyphs)
    }
}

/// Which send action a chord stands for, independent of the selected mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ChordRole {
    Newline,
    /// Sends with the selected mode.
    Primary,
    /// Sends with the mode that is not selected.
    Alternate,
}

/// Whether sending now would interact with a reply or a waiting queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReplyState {
    Idle,
    Working,
}

/// The outcome of a chord in the composer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ComposerAction {
    Newline,
    Send,
    Queue,
    Steer,
}

impl From<ComposerMode> for ComposerAction {
    fn from(mode: ComposerMode) -> Self {
        match mode {
            ComposerMode::Queue => Self::Queue,
            ComposerMode::Steer => Self::Steer,
        }
    }
}

pub(crate) fn chord_role(send: SendMode, chord: Chord) -> ChordRole {
    match (send, chord.command, chord.shift) {
        (SendMode::Enter, false, false) | (SendMode::CommandEnter, true, false) => {
            ChordRole::Primary
        }
        (SendMode::Enter, true, false) | (SendMode::CommandEnter, true, true) => {
            ChordRole::Alternate
        }
        _ => ChordRole::Newline,
    }
}

pub(crate) fn role_action(
    role: ChordRole,
    selected: ComposerMode,
    state: ReplyState,
) -> ComposerAction {
    match (role, state) {
        (ChordRole::Newline, _) => ComposerAction::Newline,
        (_, ReplyState::Idle) => ComposerAction::Send,
        (ChordRole::Primary, ReplyState::Working) => selected.into(),
        (ChordRole::Alternate, ReplyState::Working) => selected.other().into(),
    }
}

/// The key hint under the composer. While a reply runs: the selected mode, the
/// other mode, and a new line, in that order. Otherwise sending and a new line.
pub(crate) fn hint(send: SendMode, selected: ComposerMode, state: ReplyState) -> Vec<HintItem> {
    let keystroke_for = |role| {
        Chord::ALL
            .into_iter()
            .find(|chord| chord_role(send, *chord) == role)
            .map_or("", Chord::keystroke)
    };

    if state == ReplyState::Idle {
        return vec![
            HintItem {
                keystroke: keystroke_for(ChordRole::Primary),
                label: "send",
            },
            HintItem {
                keystroke: keystroke_for(ChordRole::Newline),
                label: "new line",
            },
        ];
    }

    vec![
        HintItem {
            keystroke: keystroke_for(ChordRole::Primary),
            label: verb(selected),
        },
        HintItem {
            keystroke: keystroke_for(ChordRole::Alternate),
            label: verb(selected.other()),
        },
        HintItem {
            keystroke: keystroke_for(ChordRole::Newline),
            label: "new line",
        },
    ]
}

/// The hint as one line of text, for tooltips, accessibility, and plain rendering.
pub(crate) fn hint_text(items: &[HintItem]) -> String {
    items
        .iter()
        .map(|item| format!("{} {}", item.keys_text(), item.label))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The Settings description of what sending does while a reply runs, naming the
/// chord for each mode in words, as the other Settings descriptions do.
pub(crate) fn mode_description(send: SendMode, selected: ComposerMode) -> String {
    let (primary, alternate) = match send {
        SendMode::Enter => ("Enter", "Command Enter"),
        SendMode::CommandEnter => ("Command Enter", "Shift Command Enter"),
    };

    match selected {
        ComposerMode::Steer => format!(
            "{primary} stops the reply and answers your message now. {alternate} queues it for after the reply."
        ),
        ComposerMode::Queue => format!(
            "{primary} queues your message for after the reply. {alternate} stops the reply and answers it now."
        ),
    }
}

fn verb(mode: ComposerMode) -> &'static str {
    match mode {
        ComposerMode::Queue => "queue",
        ComposerMode::Steer => "steer",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTER: Chord = Chord::new(false, false);
    const SHIFT_ENTER: Chord = Chord::new(false, true);
    const COMMAND_ENTER: Chord = Chord::new(true, false);
    const SHIFT_COMMAND_ENTER: Chord = Chord::new(true, true);

    /// The full mapping from settings, modifiers, and reply state to an action.
    fn composer_action(
        send: SendMode,
        selected: ComposerMode,
        chord: Chord,
        state: ReplyState,
    ) -> ComposerAction {
        role_action(chord_role(send, chord), selected, state)
    }

    #[test]
    fn enter_to_send_runs_the_selected_mode_and_command_enter_the_other() {
        let working = ReplyState::Working;

        assert_eq!(
            composer_action(SendMode::Enter, ComposerMode::Steer, ENTER, working),
            ComposerAction::Steer
        );
        assert_eq!(
            composer_action(SendMode::Enter, ComposerMode::Steer, COMMAND_ENTER, working),
            ComposerAction::Queue
        );
        assert_eq!(
            composer_action(SendMode::Enter, ComposerMode::Queue, ENTER, working),
            ComposerAction::Queue
        );
        assert_eq!(
            composer_action(SendMode::Enter, ComposerMode::Queue, COMMAND_ENTER, working),
            ComposerAction::Steer
        );

        for mode in [ComposerMode::Queue, ComposerMode::Steer] {
            assert_eq!(
                composer_action(SendMode::Enter, mode, SHIFT_ENTER, working),
                ComposerAction::Newline
            );
        }
    }

    #[test]
    fn command_enter_to_send_runs_the_selected_mode_and_shift_command_enter_the_other() {
        let working = ReplyState::Working;
        let send = SendMode::CommandEnter;

        assert_eq!(
            composer_action(send, ComposerMode::Steer, COMMAND_ENTER, working),
            ComposerAction::Steer
        );
        assert_eq!(
            composer_action(send, ComposerMode::Steer, SHIFT_COMMAND_ENTER, working),
            ComposerAction::Queue
        );
        assert_eq!(
            composer_action(send, ComposerMode::Queue, COMMAND_ENTER, working),
            ComposerAction::Queue
        );
        assert_eq!(
            composer_action(send, ComposerMode::Queue, SHIFT_COMMAND_ENTER, working),
            ComposerAction::Steer
        );

        for mode in [ComposerMode::Queue, ComposerMode::Steer] {
            for chord in [ENTER, SHIFT_ENTER] {
                assert_eq!(
                    composer_action(send, mode, chord, working),
                    ComposerAction::Newline
                );
            }
        }
    }

    #[test]
    fn every_send_chord_just_sends_when_nothing_is_running_or_waiting() {
        for send in [SendMode::Enter, SendMode::CommandEnter] {
            for mode in [ComposerMode::Queue, ComposerMode::Steer] {
                for chord in Chord::ALL {
                    let expected = match chord_role(send, chord) {
                        ChordRole::Newline => ComposerAction::Newline,
                        ChordRole::Primary | ChordRole::Alternate => ComposerAction::Send,
                    };

                    assert_eq!(
                        composer_action(send, mode, chord, ReplyState::Idle),
                        expected,
                        "{send:?} {mode:?} {chord:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_idle_hint_names_only_sending_and_a_new_line() {
        let text = |send| hint_text(&hint(send, ComposerMode::Steer, ReplyState::Idle));

        assert_eq!(text(SendMode::Enter), "⏎ send · ⇧⏎ new line");
        assert_eq!(text(SendMode::CommandEnter), "⌘⏎ send · ⏎ new line");
    }

    #[test]
    fn hints_follow_the_selected_mode_while_a_reply_runs() {
        let text = |send, mode| hint_text(&hint(send, mode, ReplyState::Working));

        assert_eq!(
            text(SendMode::Enter, ComposerMode::Steer),
            "⏎ steer · ⌘⏎ queue · ⇧⏎ new line"
        );
        assert_eq!(
            text(SendMode::Enter, ComposerMode::Queue),
            "⏎ queue · ⌘⏎ steer · ⇧⏎ new line"
        );
        assert_eq!(
            text(SendMode::CommandEnter, ComposerMode::Steer),
            "⌘⏎ steer · ⇧⌘⏎ queue · ⏎ new line"
        );
        assert_eq!(
            text(SendMode::CommandEnter, ComposerMode::Queue),
            "⌘⏎ queue · ⇧⌘⏎ steer · ⏎ new line"
        );

        // Keycap views read the GPUI keystrokes behind those symbols.
        let item = |keystroke, label| HintItem { keystroke, label };

        assert_eq!(
            hint(
                SendMode::CommandEnter,
                ComposerMode::Steer,
                ReplyState::Working
            ),
            vec![
                item("cmd-enter", "steer"),
                item("cmd-shift-enter", "queue"),
                item("enter", "new line"),
            ]
        );
        assert_eq!(
            hint(SendMode::Enter, ComposerMode::Queue, ReplyState::Working),
            vec![
                item("enter", "queue"),
                item("cmd-enter", "steer"),
                item("shift-enter", "new line"),
            ]
        );
    }
}
