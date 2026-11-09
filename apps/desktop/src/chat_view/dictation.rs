//! Dictation into the composer through GPUI Kit's speech input.
//!
//! The Kit recognizes on the device only (`SFSpeechRecognizer` with on-device
//! recognition required), so audio never leaves the Mac. Its button hides itself
//! when the bundle has no `NSSpeechRecognitionUsageDescription`, which is the case
//! for a bare `cargo run` binary.

use gpui_kit::component::input::TextareaState;
use gpui_kit::component::speech::{SpeechError, SpeechEvent, SpeechState, SpeechStatus};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use gpui_kit::{App, Context, Entity, Subscription, Window, assets};

use super::ChatView;
use crate::ui_kit::{IconButton, icon_button};

pub(super) const PERMISSION_NOTICE: &str = "Dictation needs Microphone and Speech Recognition \
     access. Turn both on in System Settings > Privacy & Security.";
const NO_MICROPHONE_NOTICE: &str = "Dictation needs a microphone, and none is available.";
const UNSUPPORTED_NOTICE: &str = "Dictation on this Mac does not support its current language.";

/// The composer's speech session and where its transcript goes.
pub(super) struct Dictation {
    pub(super) state: Entity<SpeechState>,
    /// The session writing into the composer, if one is running.
    target: Option<Target>,
    /// The status the button was last drawn for.
    status: SpeechStatus,
    /// The recognizer's last availability answer and when it was asked. Asking
    /// queries `SFSpeechRecognizer`, too slow to repeat on every frame.
    availability: Cell<Option<(Instant, bool)>>,
    /// Whether the bundle declares speech recognition use; without it dictation
    /// can never start, so the button stays hidden.
    declared: bool,
    _subscriptions: [Subscription; 3],
}

/// How long an availability answer is reused before the recognizer is asked again.
const AVAILABILITY_TTL: Duration = Duration::from_secs(2);

/// A running session writes its transcript after `base`, the composer text when
/// it started. `written` is the composer text as dictation last set it, so a
/// difference means the user typed or sent the message in the meantime.
struct Target {
    base: String,
    written: String,
}

impl Dictation {
    pub(super) fn new(
        state: Entity<SpeechState>,
        input: &Entity<TextareaState>,
        window: &mut Window,
        cx: &mut Context<ChatView>,
    ) -> Self {
        let speech = cx.subscribe_in(&state, window, |this, _, event, window, cx| {
            this.dictation_event(event, window, cx);
        });
        // Observed rather than subscribed: sending clears the composer with
        // `set_value`, which notifies but emits no `InputEvent::Change`.
        let edits = cx.observe(input, |this, _, cx| {
            this.follow_dictation_unless_edited(cx);
        });
        // The state notifies for every input level while listening; redraw the
        // composer only when the button changes.
        let status = cx.observe(&state, |this, state, cx| {
            let status = state.read(cx).status();
            if this.dictation.status != status {
                this.dictation.status = status;
                cx.notify();
            }
        });

        Self {
            state,
            target: None,
            status: SpeechStatus::Idle,
            availability: Cell::new(None),
            declared: halfstep_macos::declares_speech_recognition_use(),
            _subscriptions: [speech, edits, status],
        }
    }
}

impl Dictation {
    fn is_available(&self, speech: &SpeechState, cx: &App) -> bool {
        let now = Instant::now();
        if let Some((asked, available)) = self.availability.get()
            && now.duration_since(asked) < AVAILABILITY_TTL
        {
            return available;
        }
        let available = speech.is_available(cx);
        self.availability.set(Some((now, available)));

        available
    }
}

impl ChatView {
    /// Ends a running dictation, keeping the words heard so far. Called when the
    /// composer leaves the screen, so the microphone never stays on out of sight.
    pub(crate) fn stop_dictation(&mut self, cx: &mut Context<Self>) {
        self.dictation.state.update(cx, |state, cx| state.stop(cx));
    }

    /// The composer's microphone button, or nothing when this build cannot
    /// recognize speech at all (no usage description or recognizer).
    ///
    /// Denied access also makes the recognizer unavailable, so the button stays
    /// then: pressing it reports the denial with a way to System Settings.
    pub(super) fn dictation_button(&self, cx: &mut Context<Self>) -> Option<IconButton> {
        let speech = self.dictation.state.read(cx);
        let status = speech.status();
        let possible = self.dictation.declared && speech.has_recognizer();
        if !status.is_active() && !possible && !self.dictation.is_available(speech, cx) {
            return None;
        }

        let (icon, label) = if status.is_capturing() {
            (assets::IconName::Square, "Stop dictation")
        } else {
            (assets::IconName::Mic, "Dictate a message")
        };
        // While the last words arrive there is nothing to press.
        Some(
            icon_button("dictate", icon, label)
                .disabled(status == SpeechStatus::Stopping)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dictation
                        .state
                        .update(cx, |state, cx| state.toggle(cx));
                })),
        )
    }

    fn dictation_event(
        &mut self,
        event: &SpeechEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SpeechEvent::Started => {
                let base = self.input.read(cx).value().to_string();
                self.dictation.target = Some(Target {
                    written: base.clone(),
                    base,
                });
            }
            SpeechEvent::Partial(transcript) => self.write_transcript(transcript, window, cx),
            SpeechEvent::Final(transcript) => {
                self.write_transcript(transcript, window, cx);
                self.dictation.target = None;
            }
            SpeechEvent::Cancelled => {
                if let Some(target) = self.dictation.target.take() {
                    self.set_composer_text(&target.base, window, cx);
                }
            }
            SpeechEvent::Error(error) => {
                self.dictation.target = None;
                self.notice = Some(error_notice(error));
                cx.notify();
            }
        }
    }

    fn write_transcript(&mut self, transcript: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.follow_dictation_unless_edited(cx) {
            return;
        }
        let Some(target) = self.dictation.target.as_mut() else {
            return;
        };

        let text = compose(&target.base, transcript);
        target.written.clone_from(&text);
        self.set_composer_text(&text, window, cx);
    }

    /// Whether dictation still owns the composer text. When the user changed it,
    /// typing or sending, the session ends and keeps what they have.
    fn follow_dictation_unless_edited(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = &self.dictation.target else {
            return false;
        };
        if self.input.read(cx).value().as_ref() == target.written {
            return true;
        }

        // Clear the target first so the `Cancelled` event restores nothing.
        self.dictation.target = None;
        self.dictation
            .state
            .update(cx, |state, cx| state.cancel(cx));

        false
    }

    pub(super) fn set_composer_text(
        &self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.set_value(text.to_owned(), window, cx);
            // `set_value` puts the caret at the start of a multi-line field.
            input.set_selected_range(text.len()..text.len(), cx);
        });
    }
}

/// The composer text for `transcript` dictated after `base`.
fn compose(base: &str, transcript: &str) -> String {
    let transcript = transcript.trim_start();
    if base.is_empty() || transcript.is_empty() || base.ends_with(char::is_whitespace) {
        return format!("{base}{transcript}");
    }

    format!("{base} {transcript}")
}

fn error_notice(error: &SpeechError) -> String {
    match error {
        SpeechError::PermissionDenied => PERMISSION_NOTICE.to_owned(),
        SpeechError::NoInputDevice => NO_MICROPHONE_NOTICE.to_owned(),
        SpeechError::Unsupported => UNSUPPORTED_NOTICE.to_owned(),
        other => format!("Dictation stopped: {other}."),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::component::speech::{
        AudioFormat, AudioInput, AudioSink, RecognitionSession, SpeechRecognizer, SpeechSink,
        SpeechStatus,
    };
    use gpui_kit::{
        App, AppContext, Bounds, Point, TestAppContext, VisualTestContext, WindowBounds,
        WindowOptions, px, size,
    };

    use super::*;
    use crate::{appearance::UiMetrics, chat_view::alignment_tests::fixture};

    /// Hands the session's sink to the test, which then speaks for it.
    #[derive(Clone, Default)]
    struct FakeRecognizer {
        sink: Rc<RefCell<Option<SpeechSink>>>,
    }

    struct FakeSession;

    impl SpeechRecognizer for FakeRecognizer {
        fn start(
            &self,
            sink: SpeechSink,
            _: &mut App,
        ) -> Result<Box<dyn RecognitionSession>, SpeechError> {
            *self.sink.borrow_mut() = Some(sink);

            Ok(Box::new(FakeSession))
        }
    }

    /// A recognizer the system reports as unusable, as on a build without the speech
    /// usage description. Injected, so the test does not depend on this Mac's
    /// dictation settings or on-device models.
    struct UnavailableRecognizer;

    impl SpeechRecognizer for UnavailableRecognizer {
        fn is_available(&self, _: &App) -> bool {
            false
        }

        fn start(
            &self,
            _: SpeechSink,
            _: &mut App,
        ) -> Result<Box<dyn RecognitionSession>, SpeechError> {
            Err(SpeechError::Unsupported)
        }
    }

    impl RecognitionSession for FakeSession {
        fn push_audio(&mut self, _: &[i16], _: &mut App) {}

        fn finish(&mut self, _: &mut App) {}
    }

    /// Captures nothing; only the recognizer's results matter here.
    struct SilentInput;

    impl AudioInput for SilentInput {
        fn start(
            &self,
            _: AudioFormat,
            _: AudioSink,
            _: &mut App,
        ) -> Result<Subscription, SpeechError> {
            Ok(Subscription::new(|| {}))
        }
    }

    fn open(cx: &mut TestAppContext) -> (VisualTestContext, Entity<ChatView>, FakeRecognizer) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let recognizer = FakeRecognizer::default();
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(440.), px(600.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let recognizer = recognizer.clone();
                    cx.new(|cx| {
                        let mut chat = fixture(window, cx);
                        let state = cx.new(|cx| {
                            SpeechState::new(cx)
                                .recognizer(recognizer)
                                .input(SilentInput)
                        });
                        chat.dictation = Dictation::new(state, &chat.input, window, cx);
                        chat
                    })
                },
            )
            .expect("open dictation fixture")
        });

        (VisualTestContext::from_window(window, cx), view, recognizer)
    }

    fn type_draft(window_cx: &mut VisualTestContext, view: &Entity<ChatView>, text: &str) {
        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| chat.set_composer_text(text, window, cx))
        });
    }

    fn start(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) {
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.dictation.state.update(cx, |state, cx| state.start(cx))
            })
        });
        window_cx.run_until_parked();
    }

    fn speak(
        window_cx: &mut VisualTestContext,
        recognizer: &FakeRecognizer,
        speak: impl FnOnce(&SpeechSink, &mut App),
    ) {
        let sink = recognizer.sink.borrow().clone().expect("session started");
        window_cx.update(|_, cx| speak(&sink, cx));
        window_cx.run_until_parked();
    }

    fn composer(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> String {
        view.read_with(window_cx, |chat, cx| {
            chat.input.read(cx).value().to_string()
        })
    }

    fn status(window_cx: &mut VisualTestContext, view: &Entity<ChatView>) -> SpeechStatus {
        view.read_with(window_cx, |chat, cx| chat.dictation.state.read(cx).status())
    }

    #[test]
    fn transcripts_follow_the_draft_with_one_space() {
        assert_eq!(compose("", "Hello"), "Hello");
        assert_eq!(compose("Draft", "hello"), "Draft hello");
        assert_eq!(compose("Draft ", "hello"), "Draft hello");
        assert_eq!(compose("Line\n", " hello"), "Line\nhello");
        assert_eq!(compose("Draft", ""), "Draft");
    }

    #[gpui::test]
    fn the_button_shows_only_when_speech_can_be_recognized(cx: &mut TestAppContext) {
        let (mut window_cx, view, _) = open(cx);
        let shown = |window_cx: &mut VisualTestContext| {
            window_cx
                .update(|_, cx| view.update(cx, |chat, cx| chat.dictation_button(cx).is_some()))
        };
        assert!(shown(&mut window_cx));

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                let state = cx.new(|cx| {
                    SpeechState::new(cx)
                        .recognizer(UnavailableRecognizer)
                        .input(SilentInput)
                });
                chat.dictation = Dictation::new(state, &chat.input, window, cx);
            })
        });
        assert!(!shown(&mut window_cx));
    }

    #[gpui::test]
    fn dictation_writes_after_the_draft_until_the_final_result(cx: &mut TestAppContext) {
        let (mut window_cx, view, recognizer) = open(cx);
        type_draft(&mut window_cx, &view, "Draft");

        start(&mut window_cx, &view);
        speak(&mut window_cx, &recognizer, |sink, cx| {
            sink.ready(cx);
            sink.hypothesis("hello there", cx);
        });
        assert_eq!(composer(&mut window_cx, &view), "Draft hello there");

        speak(&mut window_cx, &recognizer, |sink, cx| {
            sink.phrase("Hello there.", cx);
            sink.finish(cx);
        });
        assert_eq!(composer(&mut window_cx, &view), "Draft Hello there.");
        assert_eq!(status(&mut window_cx, &view), SpeechStatus::Idle);
        assert!(view.read_with(&window_cx, |chat, _| chat.dictation.target.is_none()));
    }

    #[gpui::test]
    fn cancelling_restores_the_draft(cx: &mut TestAppContext) {
        let (mut window_cx, view, recognizer) = open(cx);
        type_draft(&mut window_cx, &view, "Draft");

        start(&mut window_cx, &view);
        speak(&mut window_cx, &recognizer, |sink, cx| {
            sink.hypothesis("never mind", cx)
        });
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.dictation
                    .state
                    .update(cx, |state, cx| state.cancel(cx))
            })
        });
        window_cx.run_until_parked();

        assert_eq!(composer(&mut window_cx, &view), "Draft");
    }

    #[gpui::test]
    fn sending_or_typing_ends_the_session_and_keeps_the_text(cx: &mut TestAppContext) {
        let (mut window_cx, view, recognizer) = open(cx);

        start(&mut window_cx, &view);
        speak(&mut window_cx, &recognizer, |sink, cx| {
            sink.hypothesis("send this", cx)
        });
        // Sending clears the composer the same way, with `set_value`.
        type_draft(&mut window_cx, &view, "");
        window_cx.run_until_parked();
        assert_eq!(
            status(&mut window_cx, &view),
            SpeechStatus::Idle,
            "the microphone closes without waiting for more speech"
        );

        speak(&mut window_cx, &recognizer, |sink, cx| {
            sink.hypothesis("send this now", cx)
        });
        assert_eq!(composer(&mut window_cx, &view), "");
    }

    #[gpui::test]
    fn leaving_the_composer_for_another_screen_stops_listening(cx: &mut TestAppContext) {
        let screens: [fn(&mut ChatView, &mut Window, &mut Context<ChatView>); 2] =
            [ChatView::show_history, ChatView::open_context];

        for show in screens {
            let (mut window_cx, view, _) = open(cx);
            start(&mut window_cx, &view);
            assert!(status(&mut window_cx, &view).is_capturing());

            window_cx.update(|window, cx| view.update(cx, |chat, cx| show(chat, window, cx)));
            window_cx.run_until_parked();

            assert!(!status(&mut window_cx, &view).is_capturing());
        }
    }

    #[gpui::test]
    fn denied_access_explains_where_to_turn_it_on(cx: &mut TestAppContext) {
        let (mut window_cx, view, recognizer) = open(cx);

        start(&mut window_cx, &view);
        speak(&mut window_cx, &recognizer, |sink, cx| {
            sink.error(SpeechError::PermissionDenied, cx)
        });

        assert_eq!(
            view.read_with(&window_cx, |chat, _| chat.notice.clone())
                .as_deref(),
            Some(PERMISSION_NOTICE)
        );
        assert_eq!(status(&mut window_cx, &view), SpeechStatus::Idle);
    }
}
