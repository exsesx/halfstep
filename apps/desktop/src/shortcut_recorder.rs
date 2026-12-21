//! A shortcut recorder in the manner of macOS Settings: click the field, press
//! a key combination, and it is recorded. Escape cancels, Delete removes the
//! shortcut. Settings uses one for each global shortcut.
//!
//! Recorded shortcuts use global-hotkey's syntax, such as `Control+Option+S`,
//! which `halfstep_macos` parses and validates when the owner registers them.
//! GPUI reports the character a key types while global-hotkey registers a key
//! position, so keys translate through the US layout.

use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, Context, EventEmitter, FocusHandle, Keystroke, Modifiers, ModifiersChangedEvent,
    SharedString, Subscription, Window, div, prelude::*,
};

use crate::{appearance::UiMetrics, ui_kit};

/// Keys GPUI reports alone when a single modifier is pressed and released.
const MODIFIER_KEYS: [&str; 5] = ["shift", "control", "alt", "platform", "function"];

/// GPUI's name for a key, and global-hotkey's name for the same key.
const NAMED_KEYS: [(&str, &str); 26] = [
    ("space", "Space"),
    ("enter", "Enter"),
    ("tab", "Tab"),
    ("backspace", "Backspace"),
    ("delete", "Delete"),
    ("escape", "Escape"),
    ("up", "ArrowUp"),
    ("down", "ArrowDown"),
    ("left", "ArrowLeft"),
    ("right", "ArrowRight"),
    ("home", "Home"),
    ("end", "End"),
    ("pageup", "PageUp"),
    ("pagedown", "PageDown"),
    ("insert", "Insert"),
    ("-", "Minus"),
    ("=", "Equal"),
    ("[", "BracketLeft"),
    ("]", "BracketRight"),
    ("\\", "Backslash"),
    (";", "Semicolon"),
    ("'", "Quote"),
    (",", "Comma"),
    (".", "Period"),
    ("/", "Slash"),
    ("`", "Backquote"),
];

/// Shortcuts every app or macOS itself relies on, in global-hotkey's syntax. A
/// global shortcut takes its keys from every app, so these would stop copying,
/// quitting, switching apps, or taking screenshots everywhere.
const RESERVED_SHORTCUTS: [&str; 22] = [
    "Command+A",
    "Command+C",
    "Command+V",
    "Command+X",
    "Command+Z",
    "Shift+Command+Z",
    "Command+S",
    "Command+F",
    "Command+Q",
    "Command+W",
    "Command+H",
    "Command+M",
    "Command+Tab",
    "Shift+Command+Tab",
    "Command+Space",
    "Option+Command+Space",
    "Control+Space",
    "Command+Backquote",
    "Option+Command+Escape",
    "Shift+Command+3",
    "Shift+Command+4",
    "Shift+Command+5",
];

/// GPUI reports Shift with a digit or symbol as the shifted character and no
/// Shift; these are the US keys that type them.
const SHIFTED_SYMBOLS: [(&str, &str); 21] = [
    ("!", "1"),
    ("@", "2"),
    ("#", "3"),
    ("$", "4"),
    ("%", "5"),
    ("^", "6"),
    ("&", "7"),
    ("*", "8"),
    ("(", "9"),
    (")", "0"),
    ("_", "-"),
    ("+", "="),
    ("{", "["),
    ("}", "]"),
    ("|", "\\"),
    (":", ";"),
    ("\"", "'"),
    ("<", ","),
    (">", "."),
    ("?", "/"),
    ("~", "`"),
];

/// The highest function key macOS registers as a global shortcut.
const LAST_FUNCTION_KEY: u8 = 20;

/// What a recorder reports to its owner.
#[derive(Clone)]
pub(crate) enum ShortcutRecorderEvent {
    /// Recording started or stopped.
    RecordingChanged,
    /// A combination was pressed. The owner registers it, then calls
    /// [`ShortcutRecorder::set_shortcut`] or [`ShortcutRecorder::reject`].
    Recorded(String),
    /// The user asked to remove the shortcut.
    Cleared,
}

/// One shortcut field and its Clear button. The owner supplies the saved
/// shortcut, so a combination the system refuses never shows as saved.
pub(crate) struct ShortcutRecorder {
    field_id: &'static str,
    clear_id: &'static str,
    name: &'static str,
    focus_handle: FocusHandle,
    shortcut: Option<String>,
    caption: SharedString,
    notice: Option<SharedString>,
    held: Modifiers,
    /// Present only while recording: takes every keystroke before key bindings.
    interceptor: Option<Subscription>,
    _blur: Subscription,
}

impl EventEmitter<ShortcutRecorderEvent> for ShortcutRecorder {}

impl ShortcutRecorder {
    /// `name` labels the field for VoiceOver, such as "Global shortcut".
    pub(crate) fn new(
        (field_id, clear_id): (&'static str, &'static str),
        name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // Also fires when Settings closes or the panel stops being key, so a
        // recording never outlives the field.
        let blur = cx.on_blur(&focus_handle, window, |this, _, cx| {
            this.stop_recording(cx);
        });

        Self {
            field_id,
            clear_id,
            name,
            focus_handle,
            shortcut: None,
            caption: SharedString::default(),
            notice: None,
            held: Modifiers::default(),
            interceptor: None,
            _blur: blur,
        }
    }

    /// Shows the saved shortcut and the caption under the field when idle.
    pub(crate) fn set_shortcut(
        &mut self,
        shortcut: Option<String>,
        caption: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.shortcut = shortcut;
        self.caption = caption.into();
        cx.notify();
    }

    pub(crate) fn is_recording(&self) -> bool {
        self.interceptor.is_some()
    }

    /// Explains why the last combination was refused and records again.
    pub(crate) fn reject(
        &mut self,
        notice: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_recording(window, cx);
        self.notice = Some(notice.into());
        cx.notify();
    }

    fn start_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_recording() {
            return;
        }

        self.notice = None;
        self.held = window.modifiers();
        self.focus_handle.focus(window, cx);
        let recorder = cx.weak_entity();
        self.interceptor = Some(cx.intercept_keystrokes(move |event, window, cx| {
            let swallowed = recorder
                .update(cx, |recorder, cx| {
                    recorder.handle_keystroke(&event.keystroke, window, cx)
                })
                .unwrap_or(false);

            if swallowed {
                cx.stop_propagation();
            }
        }));
        cx.emit(ShortcutRecorderEvent::RecordingChanged);
        cx.notify();
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if self.interceptor.take().is_none() {
            return;
        }

        self.held = Modifiers::default();
        cx.emit(ShortcutRecorderEvent::RecordingChanged);
        cx.notify();
    }

    /// Returns whether the keystroke was consumed, which keeps bindings such
    /// as Command-Comma from acting on it. Lone modifiers are not consumed.
    fn handle_keystroke(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.focus_handle.is_focused(window) {
            self.stop_recording(cx);

            return false;
        }

        match press(keystroke) {
            // Let a lone modifier's release through: the modifiers-changed
            // listener that clears the held-key preview runs only if it propagates.
            None => return false,
            Some(Press::Cancel) => {
                self.notice = None;
                self.stop_recording(cx);
            }
            Some(Press::Clear) => {
                self.notice = None;
                self.stop_recording(cx);
                cx.emit(ShortcutRecorderEvent::Cleared);
            }
            Some(Press::Shortcut(shortcut)) => {
                self.notice = None;
                self.stop_recording(cx);
                cx.emit(ShortcutRecorderEvent::Recorded(shortcut));
            }
            Some(Press::Unsupported) => {
                self.notice = Some("That key can't be part of a global shortcut.".into());
                cx.notify();
            }
            Some(Press::Reserved) => {
                self.notice = Some(
                    "Other apps or macOS use that shortcut, so it would stop working there. Try another."
                        .into(),
                );
                cx.notify();
            }
        }

        true
    }

    fn field_content(&self, cx: &Context<Self>) -> (AnyElement, String) {
        let muted = |text: &'static str| {
            div()
                .text_color(cx.theme().muted_foreground)
                .child(text)
                .into_any_element()
        };

        if self.is_recording() {
            let label = format!(
                "{}, recording. Press a key combination, or Escape to cancel.",
                self.name
            );
            if !self.held.modified() {
                return (muted("Press a shortcut"), label);
            }

            let held = Keystroke {
                modifiers: self.held,
                key: String::new(),
                key_char: None,
            };

            return (ui_kit::keystroke_value(&held, cx), label);
        }

        let Some(shortcut) = &self.shortcut else {
            return (
                muted("Record shortcut"),
                format!("{}, not assigned. Press to record one.", self.name),
            );
        };

        match display_keystroke(shortcut) {
            Some(stroke) => (
                ui_kit::keystroke_value(&stroke, cx),
                format!(
                    "{}, {}. Press to record a new one.",
                    self.name,
                    ui_kit::keystroke_label(&stroke, cx)
                ),
            ),
            None => (
                div().child(shortcut.clone()).into_any_element(),
                format!("{}, {shortcut}. Press to record a new one.", self.name),
            ),
        }
    }
}

impl Render for ShortcutRecorder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        let recording = self.is_recording();
        let (content, label) = self.field_content(cx);

        let field = Button::new(self.field_id)
            .outline()
            .with_size(metrics.control_size())
            .w_full()
            .track_focus(&self.focus_handle)
            .selected(recording)
            .accessibility_id(self.field_id)
            .accessibility_label(label)
            .child(content)
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, cx| {
                if this.is_recording() {
                    this.held = event.modifiers;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|this, _, window, cx| this.start_recording(window, cx)));

        let clear = Button::new(self.clear_id)
            .ghost()
            .with_size(metrics.control_size())
            .label("Clear")
            .disabled(self.shortcut.is_none())
            .on_click(cx.listener(|this, _, _, cx| {
                this.notice = None;
                this.stop_recording(cx);
                cx.emit(ShortcutRecorderEvent::Cleared);
            }));

        let caption = match (&self.notice, recording) {
            (Some(notice), _) => div().text_color(cx.theme().danger).child(notice.clone()),
            (None, true) => h_flex()
                .flex_wrap()
                .gap(metrics.spacing(4.))
                .text_color(cx.theme().muted_foreground)
                .child("Press the keys together.")
                .child(ui_kit::key_hint("escape", cx))
                .child("cancels,")
                .child(ui_kit::key_hint("backspace", cx))
                .child("removes the shortcut."),
            (None, false) => div()
                .text_color(cx.theme().muted_foreground)
                .child(self.caption.clone()),
        };

        v_flex()
            .w_full()
            .gap(metrics.spacing(8.))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap(metrics.spacing(8.))
                    // The field hugs its keys, like the other settings controls.
                    .child(div().min_w(metrics.text(140.)).max_w_full().child(field))
                    .child(clear),
            )
            .child(caption.text_xs().line_height(gpui_kit::relative(1.4)))
    }
}

/// What a keystroke means while recording.
#[derive(Debug, PartialEq, Eq)]
enum Press {
    Cancel,
    Clear,
    Shortcut(String),
    /// A key global-hotkey has no name for, such as a non-US character.
    Unsupported,
    /// A combination other apps or macOS rely on; see [`RESERVED_SHORTCUTS`].
    Reserved,
}

/// Classifies a keystroke; `None` for a lone modifier, which keeps recording.
fn press(keystroke: &Keystroke) -> Option<Press> {
    if MODIFIER_KEYS.contains(&keystroke.key.as_str()) {
        return None;
    }

    let modifiers = keystroke.modifiers;
    let bare = !(modifiers.control || modifiers.alt || modifiers.shift || modifiers.platform);

    if bare {
        match keystroke.key.as_str() {
            "escape" => return Some(Press::Cancel),
            "backspace" | "delete" => return Some(Press::Clear),
            _ => {}
        }
    }

    Some(match hotkey_text(keystroke) {
        Some(shortcut) if RESERVED_SHORTCUTS.contains(&shortcut.as_str()) => Press::Reserved,
        Some(shortcut) => Press::Shortcut(shortcut),
        None => Press::Unsupported,
    })
}

/// Writes a keystroke in global-hotkey's syntax, modifiers in macOS order.
/// GPUI's Fn flag has no global-hotkey equivalent and is dropped.
fn hotkey_text(keystroke: &Keystroke) -> Option<String> {
    let (key, shifted) = match SHIFTED_SYMBOLS
        .iter()
        .find(|(symbol, _)| *symbol == keystroke.key)
    {
        Some((_, base)) => (*base, true),
        None => (keystroke.key.as_str(), false),
    };
    let key = hotkey_key(key)?;
    let modifiers = keystroke.modifiers;
    let names = [
        (modifiers.control, "Control"),
        (modifiers.alt, "Option"),
        (modifiers.shift || shifted, "Shift"),
        (modifiers.platform, "Command"),
    ];

    let text = names
        .into_iter()
        .filter_map(|(held, name)| held.then_some(name))
        .chain(std::iter::once(key.as_str()))
        .collect::<Vec<_>>()
        .join("+");

    Some(text)
}

/// global-hotkey's name for a GPUI key.
fn hotkey_key(key: &str) -> Option<String> {
    if let Some((_, name)) = NAMED_KEYS.iter().find(|(gpui, _)| *gpui == key) {
        return Some((*name).to_owned());
    }

    let mut chars = key.chars();
    if let (Some(character), None) = (chars.next(), chars.next())
        && character.is_ascii_alphanumeric()
    {
        return Some(character.to_ascii_uppercase().to_string());
    }

    key.strip_prefix('f')
        .and_then(|number| number.parse::<u8>().ok())
        .filter(|number| (1..=LAST_FUNCTION_KEY).contains(number))
        .map(|number| format!("F{number}"))
}

/// Reads a saved shortcut back into a keystroke for display. Accepts the
/// spellings global-hotkey does, so shortcuts typed before the recorder
/// existed still show as key caps; `None` shows the text as written.
fn display_keystroke(shortcut: &str) -> Option<Keystroke> {
    let mut modifiers = Modifiers::default();
    let mut key = None;

    for token in shortcut.split('+').map(str::trim) {
        match token.to_ascii_uppercase().as_str() {
            "CONTROL" | "CTRL" => modifiers.control = true,
            "OPTION" | "ALT" => modifiers.alt = true,
            "SHIFT" => modifiers.shift = true,
            "COMMAND" | "CMD" | "SUPER" | "META" | "COMMANDORCONTROL" | "COMMANDORCTRL"
            | "CMDORCTRL" | "CMDORCONTROL" => modifiers.platform = true,
            _ if key.is_none() => key = Some(gpui_key(token)?),
            _ => return None,
        }
    }

    Some(Keystroke {
        modifiers,
        key: key?,
        key_char: None,
    })
}

/// GPUI's name for a global-hotkey key token.
fn gpui_key(token: &str) -> Option<String> {
    if token.eq_ignore_ascii_case("esc") {
        return Some("escape".to_owned());
    }

    if let Some((gpui, _)) = NAMED_KEYS
        .iter()
        .find(|(gpui, name)| name.eq_ignore_ascii_case(token) || gpui.eq_ignore_ascii_case(token))
    {
        return Some((*gpui).to_owned());
    }

    let upper = token.to_ascii_uppercase();
    let base = upper
        .strip_prefix("KEY")
        .or_else(|| upper.strip_prefix("DIGIT"))
        .filter(|rest| rest.len() == 1)
        .unwrap_or(&upper);

    let mut chars = base.chars();
    if let (Some(character), None) = (chars.next(), chars.next())
        && character.is_ascii_alphanumeric()
    {
        return Some(character.to_ascii_lowercase().to_string());
    }

    base.strip_prefix('F')
        .and_then(|number| number.parse::<u8>().ok())
        .filter(|number| (1..=24).contains(number))
        .map(|number| format!("f{number}"))
}

#[cfg(test)]
mod tests {
    use super::{Press, display_keystroke, press};
    use gpui_kit::{Keystroke, Modifiers};

    fn keystroke(source: &'static str) -> Keystroke {
        Keystroke::parse(source).expect("keystroke")
    }

    fn recorded(source: &'static str) -> Option<Press> {
        press(&keystroke(source))
    }

    /// What display depends on; `Keystroke::parse` may also fill `key_char`.
    fn parts(stroke: Keystroke) -> (Modifiers, String) {
        (stroke.modifiers, stroke.key)
    }

    fn displayed(shortcut: &str) -> Option<(Modifiers, String)> {
        display_keystroke(shortcut).map(parts)
    }

    fn expected(source: &'static str) -> Option<(Modifiers, String)> {
        Some(parts(keystroke(source)))
    }

    #[test]
    fn combinations_record_in_global_hotkey_syntax_and_macos_order() {
        let shortcut = |source| match recorded(source) {
            Some(Press::Shortcut(text)) => text,
            other => panic!("{source} recorded as {other:?}"),
        };

        assert_eq!(shortcut("ctrl-alt-s"), "Control+Option+S");
        assert_eq!(shortcut("cmd-shift-k"), "Shift+Command+K");
        assert_eq!(
            shortcut("ctrl-alt-shift-cmd-space"),
            "Control+Option+Shift+Command+Space"
        );
        assert_eq!(shortcut("ctrl-left"), "Control+ArrowLeft");
        assert_eq!(shortcut("alt-,"), "Option+Comma");
        assert_eq!(shortcut("f8"), "F8");
        assert_eq!(shortcut("shift-f12"), "Shift+F12");
        assert_eq!(shortcut("cmd-backspace"), "Command+Backspace");
        assert_eq!(shortcut("ctrl-escape"), "Control+Escape");
    }

    #[test]
    fn shifted_symbols_record_as_shift_and_their_us_key() {
        let shifted = Keystroke {
            key: "!".to_owned(),
            ..keystroke("ctrl-alt-1")
        };
        let question = Keystroke {
            key: "?".to_owned(),
            ..keystroke("cmd-/")
        };

        assert_eq!(
            press(&shifted),
            Some(Press::Shortcut("Control+Option+Shift+1".to_owned()))
        );
        assert_eq!(
            press(&question),
            Some(Press::Shortcut("Shift+Command+Slash".to_owned()))
        );
    }

    #[test]
    fn editing_and_system_shortcuts_are_refused() {
        for reserved in [
            "cmd-c",
            "cmd-v",
            "cmd-q",
            "cmd-tab",
            "cmd-space",
            "cmd-`",
            "cmd-shift-z",
            "cmd-#",
            "ctrl-space",
            "cmd-alt-escape",
        ] {
            assert_eq!(recorded(reserved), Some(Press::Reserved), "{reserved}");
        }

        assert_eq!(
            recorded("cmd-shift-c"),
            Some(Press::Shortcut("Shift+Command+C".to_owned()))
        );
        assert_eq!(
            recorded("ctrl-alt-space"),
            Some(Press::Shortcut("Control+Option+Space".to_owned()))
        );
    }

    #[test]
    fn bare_escape_cancels_and_bare_delete_clears() {
        assert_eq!(recorded("escape"), Some(Press::Cancel));
        assert_eq!(recorded("backspace"), Some(Press::Clear));
        assert_eq!(recorded("delete"), Some(Press::Clear));
    }

    #[test]
    fn lone_modifiers_keep_recording_and_unknown_keys_are_refused() {
        for key in ["shift", "control", "alt", "platform", "function"] {
            assert_eq!(
                press(&Keystroke {
                    key: key.to_owned(),
                    ..keystroke("a")
                }),
                None
            );
        }

        let non_us = Keystroke {
            key: "ö".to_owned(),
            ..keystroke("ctrl-a")
        };

        assert_eq!(press(&non_us), Some(Press::Unsupported));
        assert_eq!(recorded("ctrl-f21"), Some(Press::Unsupported));
    }

    #[test]
    fn ordinary_keys_record_so_the_native_check_can_explain_the_modifier_rule() {
        assert_eq!(recorded("a"), Some(Press::Shortcut("A".to_owned())));
        assert_eq!(
            recorded("shift-a"),
            Some(Press::Shortcut("Shift+A".to_owned()))
        );
    }

    #[test]
    fn saved_shortcuts_read_back_as_keystrokes() {
        assert_eq!(displayed("Control+Option+S"), expected("ctrl-alt-s"));
        assert_eq!(displayed("ctrl+alt+KeyS"), expected("ctrl-alt-s"));
        assert_eq!(
            displayed("CmdOrCtrl + Shift + Digit1"),
            expected("cmd-shift-1")
        );
        assert_eq!(displayed("Option+Comma"), expected("alt-,"));
        assert_eq!(displayed("F8"), expected("f8"));
        assert_eq!(displayed("Control+ArrowLeft"), expected("ctrl-left"));
        assert_eq!(displayed("Control+Esc"), expected("ctrl-escape"));
        assert_eq!(displayed("Control+S+K"), None);
        assert_eq!(displayed("Control+Unknown"), None);
        assert_eq!(displayed("Control"), None);
    }

    #[test]
    fn recorded_shortcuts_round_trip_for_display() {
        for source in [
            "ctrl-alt-s",
            "cmd-shift-k",
            "ctrl-left",
            "alt-,",
            "f8",
            "shift-cmd-space",
        ] {
            let Some(Press::Shortcut(text)) = recorded(source) else {
                panic!("{source} did not record");
            };

            assert_eq!(displayed(&text), expected(source), "{text}");
        }
    }
}
