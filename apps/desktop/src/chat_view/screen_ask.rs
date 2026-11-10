use std::time::Instant;

use gpui_kit::{Context, Task};
use halfstep_core::{ImageInput, InputMode};
use halfstep_macos::CaptureError;

use super::{ChatView, Retry, Screen, export::ToastKind};

/// Sent with the screenshot when the ask-about-screen shortcut is pressed.
pub(super) const SCREEN_PROMPT: &str = "Here's my screen. Help me with what I'm looking at.";

const BUSY_TOAST: &str = "Finishing the last request. Try again in a moment.";
const NO_MODEL_ERROR: &str =
    "Connect a provider and choose a model in Settings before asking about the screen.";
const CAPTURING_TOAST: &str = "Still capturing the screen. Try again in a moment.";

/// The screen capture under way, for the draft or for asking about the screen.
#[derive(Default)]
pub(super) struct Capture {
    pub running: bool,
    /// When the capture under way started; see [`ChatView::capture_in_flight`].
    pub started: Option<Instant>,
    pub task: Option<Task<()>>,
}

impl ChatView {
    /// Captures one display and sends it to the open conversation with a generic prompt.
    ///
    /// Leaves the composer draft and its attachments untouched. The message is queued,
    /// so a reply that is already running finishes first instead of being stopped.
    /// Returns false when the capture could not start.
    pub(crate) fn ask_about_screen(&mut self, display_id: u32, cx: &mut Context<Self>) -> bool {
        if self.capture_in_flight() || self.busy {
            let toast = if self.capture_in_flight() {
                CAPTURING_TOAST
            } else {
                BUSY_TOAST
            };
            self.show_toast(toast, ToastKind::Info, cx);

            return false;
        }

        // The shortcut is pressed from another app, so the panel says what is
        // missing without opening Settings, which would take the keyboard.
        let Some(selection) = self.selection.clone() else {
            self.error = Some(NO_MODEL_ERROR.to_owned());
            cx.notify();

            return false;
        };
        let (Some(engine), Some(session)) = (self.engine.clone(), self.snapshot.as_ref()) else {
            return false;
        };
        let session_id = session.id;
        let paused = self.reply_paused_by(session_id);

        self.screen = Screen::Conversation;
        self.error = None;
        if !self.screen_permission.is_verifying() {
            self.notice = Some("Looking at your screen…".to_owned());
        }
        let capture = self.begin_capture(display_id, cx);
        cx.notify();

        self.capture.task = Some(cx.spawn(async move |view, cx| {
            let capture = capture.await;
            let image = view.update(cx, |this, cx| {
                this.capture.running = false;
                this.notice = None;
                cx.notify();

                match capture {
                    Ok(capture) => {
                        this.screen_permission.captured();
                        this.busy = true;

                        Some(ImageInput {
                            mime_type: "image/jpeg".into(),
                            data: capture.jpeg,
                            name: Some("Screenshot".to_owned()),
                            pages: None,
                        })
                    }
                    Err(CaptureError::PermissionDenied) => {
                        this.screen_permission
                            .denied(Retry::AskAboutScreen { display_id });

                        None
                    }
                    Err(error) => {
                        this.screen_permission.failed(error.to_string());
                        this.error = Some(error.to_string());

                        None
                    }
                }
            });
            let Ok(Some(image)) = image else {
                return;
            };

            let result = engine
                .submit_with_images(
                    session_id,
                    SCREEN_PROMPT.to_owned(),
                    InputMode::Queue,
                    selection,
                    vec![image],
                )
                .await;
            let _ = view.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(_) => {
                        this.note_paused_reply(paused, cx);
                        this.scroller
                            .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        }));

        true
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{
        AppContext, Bounds, Point, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
        px, size,
    };

    use super::*;
    use crate::{appearance::UiMetrics, chat_view::alignment_tests::fixture};

    #[gpui::test]
    fn asking_without_a_model_explains_in_place(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut view = fixture(window, cx);
                    view.selection = None;

                    view
                })
            })
            .expect("open screen ask fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let opened = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = opened.clone();
        window_cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                if matches!(event, super::super::ChatEvent::OpenConnections) {
                    seen.set(true);
                }
            })
            .detach();
        });

        let started =
            window_cx.update(|_, cx| view.update(cx, |chat, cx| chat.ask_about_screen(1, cx)));

        assert!(!started);
        assert!(!opened.get(), "Settings would take the keyboard");
        view.read_with(&window_cx, |chat, _| {
            assert_eq!(chat.error.as_deref(), Some(NO_MODEL_ERROR));
        });
    }

    #[gpui::test]
    fn asking_while_a_request_runs_says_to_try_again(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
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
                    cx.new(|cx| {
                        let mut view = fixture(window, cx);
                        view.busy = true;

                        view
                    })
                },
            )
            .expect("open screen ask fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        let started =
            window_cx.update(|_, cx| view.update(cx, |chat, cx| chat.ask_about_screen(1, cx)));

        assert!(!started);
        view.read_with(&window_cx, |chat, _| {
            assert!(!chat.capture.running);
            assert_eq!(
                chat.toasts.shown.as_ref().map(|toast| toast.text.as_ref()),
                Some(BUSY_TOAST)
            );
        });
    }
}
