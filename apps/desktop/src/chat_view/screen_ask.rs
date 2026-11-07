use gpui_kit::Context;
use halfstep_core::{ImageInput, InputMode};
use halfstep_macos::CaptureError;

use super::{ChatEvent, ChatView, Retry, Screen};

/// Sent with the screenshot when the ask-about-screen shortcut is pressed.
pub(super) const SCREEN_PROMPT: &str = "Here's my screen. Help me with what I'm looking at.";

impl ChatView {
    /// Captures one display and sends it to the open conversation with a generic prompt.
    ///
    /// Leaves the composer draft and its attachments untouched. The message is queued,
    /// so a reply that is already running finishes first instead of being stopped.
    /// Returns false when the capture could not start.
    pub(crate) fn ask_about_screen(&mut self, display_id: u32, cx: &mut Context<Self>) -> bool {
        if self.capturing || self.busy {
            return false;
        }

        let Some(selection) = self.selection.clone() else {
            self.error = Some("Choose a connected account and model before sending.".to_owned());
            cx.emit(ChatEvent::OpenConnections);
            cx.notify();

            return false;
        };
        let (Some(engine), Some(session)) = (self.engine.clone(), self.snapshot.as_ref()) else {
            return false;
        };
        let session_id = session.id;

        self.screen = Screen::Conversation;
        self.capturing = true;
        self.error = None;
        if !self.screen_permission.is_verifying() {
            self.notice = Some("Looking at your screen…".to_owned());
        }
        cx.notify();

        self.capture_task = Some(cx.spawn(async move |view, cx| {
            let capture = halfstep_macos::capture_display(display_id).await;
            let image = view.update(cx, |this, cx| {
                this.capturing = false;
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
                    Ok(_) => this
                        .scroller
                        .update(cx, |scroller, cx| scroller.scroll_to_end(cx)),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        }));

        true
    }
}
