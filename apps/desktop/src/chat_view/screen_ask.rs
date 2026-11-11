use std::time::Instant;

use gpui_kit::{Context, Task};
use halfstep_core::MAX_IMAGES_PER_MESSAGE;

use super::{ChatView, Screen, export::ToastKind};

const BUSY_TOAST: &str = "Finishing the last request. Try again in a moment.";
const CAPTURING_TOAST: &str = "Still capturing the screen. Try again in a moment.";

/// The screen capture under way for the draft.
#[derive(Default)]
pub(super) struct Capture {
    pub running: bool,
    /// When the capture under way started; see [`ChatView::capture_in_flight`].
    pub started: Option<Instant>,
    pub task: Option<Task<()>>,
}

impl ChatView {
    /// Captures one display into the draft for the ask-about-screen shortcut.
    ///
    /// Writes no text and sends nothing, so each press only adds a screenshot.
    /// Returns false, with a toast saying why, when the capture could not start.
    pub(crate) fn ask_about_screen(&mut self, display_id: u32, cx: &mut Context<Self>) -> bool {
        if self.capture_screen(display_id, cx) {
            return true;
        }

        let toast = if self.capture_in_flight() {
            CAPTURING_TOAST.to_owned()
        } else if self.busy {
            BUSY_TOAST.to_owned()
        } else {
            format!("A message holds up to {MAX_IMAGES_PER_MESSAGE} images and PDFs.")
        };
        self.screen = Screen::Conversation;
        self.show_toast(toast, ToastKind::Info, cx);

        false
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
        view.read_with(&window_cx, |chat, cx| {
            assert!(!chat.capture.running);
            assert_eq!(chat.input.read(cx).value().as_ref(), "");
            assert_eq!(
                chat.toasts.shown.as_ref().map(|toast| toast.text.as_ref()),
                Some(BUSY_TOAST)
            );
        });
    }
}
