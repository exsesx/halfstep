//! Screen Recording recovery: open System Settings with a drag guide, then retry capture.

use gpui_kit::component::{
    ActiveTheme, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit::{AnyElement, Context, Task, div, prelude::*};
use halfstep_macos::{GuideEvent, PermissionGuide, PermissionGuideError};

use super::ChatView;
use crate::appearance::UiMetrics;

/// Where the user is in granting Screen Recording after a denied capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Stage {
    /// No permission problem is being shown.
    #[default]
    Hidden,
    /// A capture was denied; offer to open System Settings.
    Needed,
    /// System Settings is open with the drag card beside it.
    Guiding,
    /// Access looked granted, so the original capture is being retried.
    Verifying,
    /// macOS lists the grant but this process still cannot record.
    NeedsRestart,
    /// Opening Settings or resetting the entry failed; the text explains what to do.
    Failed(String),
}

/// The capture that was denied, repeated once access is granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Retry {
    /// Capture this display into the draft.
    Draft { display_id: u32 },
}

/// The banner's state plus the native card and its event listener, when open.
#[derive(Default)]
pub(super) struct ScreenPermission {
    stage: Stage,
    retry: Option<Retry>,
    guide: Option<PermissionGuide>,
    events: Option<Task<()>>,
}

impl ScreenPermission {
    /// The next stage after `retry` returns `PermissionDenied`.
    pub(super) fn denied(&mut self, retry: Retry) {
        let retried = self.stage == Stage::Verifying;
        self.close_guide();
        self.retry = Some(retry);
        self.stage = if retried {
            Stage::NeedsRestart
        } else {
            Stage::Needed
        };
    }

    /// Ends a check that failed for a reason other than access, so the banner
    /// offers its actions again.
    pub(super) fn failed(&mut self, error: String) {
        if self.stage == Stage::Verifying {
            self.stage = Stage::Failed(error);
        }
    }

    /// Clears the banner once a capture succeeds.
    pub(super) fn captured(&mut self) {
        self.close_guide();
        self.stage = Stage::Hidden;
    }

    pub(super) fn is_verifying(&self) -> bool {
        self.stage == Stage::Verifying
    }

    fn close_guide(&mut self) {
        self.guide = None;
        self.events = None;
    }
}

impl ChatView {
    fn show_permission_guide(&mut self, cx: &mut Context<Self>) {
        self.screen_permission.close_guide();

        match PermissionGuide::show() {
            Ok((guide, events)) => {
                self.screen_permission.guide = Some(guide);
                self.screen_permission.stage = Stage::Guiding;
                self.screen_permission.events = Some(cx.spawn(async move |view, cx| {
                    while let Ok(event) = events.recv().await {
                        let closed = view.update(cx, |this, cx| {
                            this.permission_guide_event(event, cx);
                        });

                        if closed.is_err() {
                            return;
                        }
                    }
                }));
            }
            // The pane is open; a development binary just has no icon to drag.
            Err(PermissionGuideError::NotBundled) => {
                self.screen_permission.stage = Stage::Guiding;
            }
            Err(error) => self.screen_permission.stage = Stage::Failed(error.to_string()),
        }

        cx.notify();
    }

    fn permission_guide_event(&mut self, event: GuideEvent, cx: &mut Context<Self>) {
        self.screen_permission.close_guide();

        match event {
            GuideEvent::Granted => self.verify_screen_permission(cx),
            GuideEvent::Closed => {
                self.screen_permission.stage = Stage::Needed;
                cx.notify();
            }
            _ => {}
        }
    }

    /// Retries the capture the user originally asked for, now that access may work.
    fn verify_screen_permission(&mut self, cx: &mut Context<Self>) {
        self.screen_permission.close_guide();
        self.screen_permission.stage = Stage::Verifying;
        let started = match self.screen_permission.retry {
            Some(Retry::Draft { display_id }) => self.capture_screen(display_id, cx),
            None => false,
        };
        if !started {
            // The draft is full or another request is running; the user retries later.
            self.screen_permission.stage = Stage::Needed;
            cx.notify();
        }
    }

    fn reset_screen_permission(&mut self, cx: &mut Context<Self>) {
        self.screen_permission.close_guide();
        let reset = cx.background_spawn(async { halfstep_macos::reset_screen_recording_grant() });
        self.screen_permission.events = Some(cx.spawn(async move |view, cx| {
            let result = reset.await;
            let _ = view.update(cx, |this, cx| match result {
                Ok(()) => this.show_permission_guide(cx),
                Err(error) => {
                    this.screen_permission.stage = Stage::Failed(error.to_string());
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn dismiss_screen_permission(&mut self, cx: &mut Context<Self>) {
        self.screen_permission.close_guide();
        self.screen_permission.stage = Stage::Hidden;
        cx.notify();
    }

    pub(super) fn render_screen_permission(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (message, primary) = match &self.screen_permission.stage {
            Stage::Hidden => return None,
            Stage::Needed => (
                "Screen Recording is off for Halfstep. Allow it in System Settings to capture the screen.",
                Some(("allow-screen-recording", "Allow access")),
            ),
            Stage::Guiding => (
                "Drag Halfstep from the card into the list in System Settings, then switch it on.",
                Some(("screen-recording-done", "I turned it on")),
            ),
            Stage::Verifying => ("Checking Screen Recording access…", None),
            Stage::NeedsRestart => (
                "macOS lists Halfstep, but this running copy can't record yet. Quit Halfstep and open it again, or reset the entry if it was added before a rebuild.",
                Some(("allow-screen-recording", "Open System Settings")),
            ),
            Stage::Failed(error) => (
                error.as_str(),
                Some(("allow-screen-recording", "Try again")),
            ),
        };
        let metrics = UiMetrics::read(cx);
        let stage = self.screen_permission.stage.clone();
        let mut actions = h_flex().gap(metrics.spacing(8.)).flex_wrap();

        if let Some((id, label)) = primary {
            actions = actions.child(
                Button::new(id)
                    .primary()
                    .with_size(metrics.control_size())
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| match stage {
                        Stage::Guiding => this.verify_screen_permission(cx),
                        _ => this.show_permission_guide(cx),
                    })),
            );
        }

        // A restart is what a granted but stale permission needs; resetting the
        // entry only helps once that, or adding it, has not worked.
        if matches!(self.screen_permission.stage, Stage::NeedsRestart) {
            actions = actions.child(
                Button::new("quit-for-screen-recording")
                    .outline()
                    .with_size(metrics.control_size())
                    .label("Quit Halfstep")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::Quit), cx)),
            );
        }

        if matches!(
            self.screen_permission.stage,
            Stage::NeedsRestart | Stage::Failed(_)
        ) {
            actions = actions.child(
                Button::new("reset-screen-recording")
                    .outline()
                    .with_size(metrics.control_size())
                    .label("Reset and add again")
                    .on_click(cx.listener(|this, _, _, cx| this.reset_screen_permission(cx))),
            );
        }

        if !self.screen_permission.is_verifying() {
            actions = actions.child(
                Button::new("dismiss-screen-recording")
                    .ghost()
                    .with_size(metrics.control_size())
                    .label("Not now")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss_screen_permission(cx))),
            );
        }

        Some(
            v_flex()
                .id("screen-permission")
                .role(gpui_kit::Role::Status)
                .mx(metrics.spacing(16.))
                .mb(metrics.spacing(8.))
                .p(metrics.spacing(10.))
                .gap(metrics.spacing(8.))
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary)
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .child(message.to_owned()),
                )
                .child(actions)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, TestAppContext};

    use super::*;
    use crate::chat_view::fixtures::fixture;

    fn chat(cx: &mut TestAppContext) -> Entity<ChatView> {
        crate::test_support::init(cx);

        crate::test_support::open_window(cx, None, fixture).1
    }

    #[gpui::test]
    fn granting_access_repeats_the_capture_that_was_denied(cx: &mut TestAppContext) {
        let view = chat(cx);

        for display_id in [7, 42] {
            view.update(cx, |chat, cx| assert!(chat.capture_screen(display_id, cx)));
            cx.run_until_parked();
        }

        view.update(cx, |chat, cx| {
            assert_eq!(chat.screen_permission.stage, Stage::Needed);
            chat.screen_permission.stage = Stage::Guiding;
            chat.permission_guide_event(GuideEvent::Granted, cx);

            assert_eq!(chat.screen_permission.stage, Stage::Verifying);
            assert_eq!(chat.capture.requested_displays, [7, 42, 42]);
        });
        cx.run_until_parked();

        view.update(cx, |chat, _| {
            assert!(!chat.capture.running);
            assert_eq!(chat.screen_permission.stage, Stage::NeedsRestart);

            chat.screen_permission.captured();
            assert_eq!(chat.screen_permission.stage, Stage::Hidden);
        });
    }

    #[gpui::test]
    fn closing_the_guide_or_granting_while_busy_leaves_the_retry_available(
        cx: &mut TestAppContext,
    ) {
        let view = chat(cx);

        view.update(cx, |chat, cx| {
            chat.screen_permission
                .denied(Retry::Draft { display_id: 7 });

            chat.screen_permission.stage = Stage::Guiding;
            chat.permission_guide_event(GuideEvent::Closed, cx);
            assert_eq!(chat.screen_permission.stage, Stage::Needed);
            assert!(chat.capture.requested_displays.is_empty());

            chat.busy = true;
            chat.screen_permission.stage = Stage::Guiding;
            chat.permission_guide_event(GuideEvent::Granted, cx);
            assert_eq!(chat.screen_permission.stage, Stage::Needed);
            assert!(chat.capture.requested_displays.is_empty());

            chat.busy = false;
            chat.verify_screen_permission(cx);
            assert_eq!(chat.capture.requested_displays, [7]);
        });
    }
}
