use std::time::Instant;

use gpui_kit::{Context, Task, Window};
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
    #[cfg(test)]
    pub requested_displays: Vec<u32>,
}

impl ChatView {
    /// Captures one display into the draft for the ask-about-screen shortcut.
    ///
    /// Writes no text and sends nothing, so each press only adds a screenshot.
    /// Returns false, with a toast saying why, when the capture could not start.
    pub(crate) fn ask_about_screen(
        &mut self,
        display_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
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
        self.show_toast(toast, ToastKind::Info, window, cx);

        false
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{TestAppContext, VisualTestContext, component::WindowExt as _, px, size};

    use super::*;
    use crate::{appearance::UiMetrics, chat_view::alignment_tests::fixture};

    #[gpui::test]
    fn asking_while_a_request_runs_says_to_try_again(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(600.))), |window, cx| {
                let mut view = fixture(window, cx);
                view.busy = true;

                view
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        let started = window_cx
            .update(|window, cx| view.update(cx, |chat, cx| chat.ask_about_screen(1, window, cx)));

        assert!(!started);
        assert_eq!(
            window_cx.update(|window, cx| window.notifications(cx).len()),
            1
        );
        view.read_with(&window_cx, |chat, cx| {
            assert!(!chat.capture.running);
            assert_eq!(chat.input.read(cx).value().as_ref(), "");
            assert_eq!(chat.last_toast.as_deref(), Some(BUSY_TOAST));
        });
    }
}
