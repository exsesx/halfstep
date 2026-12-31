//! The message editor, attachment strip, toolbar and shortcut hints.

use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::Textarea,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, Context, ExternalPaths, MouseButton, Pixels, assets, div, prelude::*, px,
};
use halfstep_core::ReasoningEffort;

use super::{ChatView, ContextReadout, context_ring};
use crate::{
    appearance::UiMetrics,
    composer_keys::{self, ChordRole, HintItem, ReplyState},
    icon_button, model_picker,
    settings::{ComposerMode, Density, SendMode},
    tooltips::tooltip,
    ui_kit,
};

impl ChatView {
    /// Renders the pending tray, draft and key hints with equal space above and below.
    /// The tray shows queued messages, so the hint need not count them.
    ///
    /// The model button sits close to fast mode and shrinks with its tooltip anchor.
    /// The menu groups models by provider, leaving room here for the name and effort.
    ///
    /// Clicking the editor must make the nonactivating panel key, not just focus
    /// the text field. Only a visible suggestion takes over Tab and Escape.
    /// The attachment picker stays available for text files at the image limit.
    pub(super) fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let attachments = self.render_pending_attachments(cx);
        let inset = ComposerInset::new(metrics, attachments.is_some());
        let paste_target = cx.weak_entity();
        let streaming = self.is_streaming();
        let paused = self.is_paused();
        let reply_state = self.reply_state();
        let tray = self.render_pending_tray(cx);
        let has_pending = self
            .snapshot
            .as_ref()
            .is_some_and(|session| !session.pending.is_empty());
        let model = self
            .selection
            .as_ref()
            .map(|selection| {
                format!(
                    "{} · {}",
                    selection.provider.display_name(),
                    crate::model_names::display_name(selection)
                )
            })
            .unwrap_or_else(|| "Choose a model".to_owned());
        let model_label = self
            .selection
            .as_ref()
            .map(crate::model_names::display_name)
            .unwrap_or_else(|| model.clone());
        let effort = self.effort_choice();
        let effort_label = effort
            .as_ref()
            .and_then(|effort| effort.chosen)
            .map(ReasoningEffort::label);
        let model_button_label = match effort_label {
            Some(level) => format!("Model: {model}, {level} effort. Choose a model"),
            None => format!("Model: {model}. Choose a model"),
        };
        let model_menu = self.model_menu(effort, cx);
        let fast_mode = self.selection.as_ref().and_then(|selection| {
            let view = cx.weak_entity();
            model_picker::fast_mode_button(
                selection,
                self.fast_models.is_on(selection),
                move |_, cx| {
                    let _ = view.update(cx, |this, cx| this.toggle_fast_mode(cx));
                },
                cx,
            )
        });
        let mut hint_items = composer_keys::hint(self.send_mode, self.composer_mode, reply_state);
        let keys = hint_tooltip(&hint_items, cx);
        let suggestion = self.visible_suggestion(cx);
        if suggestion.is_some() {
            Self::push_accept_hint(&mut hint_items);
        }
        let ghost = suggestion
            .as_ref()
            .and_then(|text| self.render_suggestion_text(text.clone(), cx));
        let input_label = match suggestion {
            Some(text) => format!("Message to Halfstep. Suggested: {text}. Tab to accept."),
            None => "Message to Halfstep".to_owned(),
        };

        let hint = if self.is_compacting() {
            self.render_key_hint(
                "composer-hint",
                &[],
                Some("Summarizing earlier messages to make room…"),
                cx,
            )
        } else if paused && has_pending {
            self.render_key_hint("composer-hint", &hint_items, Some("Paused"), cx)
        } else {
            self.render_key_hint("composer-hint", &hint_items, None, cx)
        };
        let usage = self.context_usage();
        let context = ContextReadout::new(&usage);
        let send_label = match (reply_state, self.composer_mode) {
            (ReplyState::Idle, _) => "Send message",
            (ReplyState::Working, ComposerMode::Queue) => "Queue message",
            (ReplyState::Working, ComposerMode::Steer) => "Steer reply",
        };

        let model_picker = tooltip(
            "choose-model-tooltip",
            model.clone(),
            model_picker::shrinkable_dropdown(
                "choose-model-menu",
                gpui_kit::Anchor::BottomRight,
                ui_kit::sized_like_icon_row(
                    Button::new("choose-model")
                        .debug_selector(|| "composer-model-button".to_owned())
                        .ghost()
                        .with_size(metrics.control_size())
                        .when(metrics.density == Density::Compact, |button| {
                            button.compact()
                        }),
                    metrics,
                )
                .px(metrics.spacing(8.))
                .max_w_full()
                .min_w_0()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap(metrics.spacing(4.))
                        .child(
                            div()
                                .debug_selector(|| "composer-model-label".to_owned())
                                .min_w_0()
                                .truncate()
                                .child(model_label),
                        )
                        .children(effort_label.map(|level| {
                            div()
                                .debug_selector(|| "composer-effort-label".to_owned())
                                .flex_none()
                                .whitespace_nowrap()
                                .text_color(cx.theme().muted_foreground)
                                .child(level)
                        }))
                        .child(
                            Icon::new(assets::IconName::ChevronDown)
                                .xsmall()
                                .flex_none()
                                .text_color(cx.theme().muted_foreground),
                        ),
                )
                .accessibility_id("composer.model")
                .accessibility_label(model_button_label),
                model_menu,
            ),
        )
        .flex()
        .min_w_0();

        v_flex()
            .w_full()
            .px(metrics.panel_gutter())
            .pb(metrics.spacing(12.))
            .pt(metrics.spacing(12.))
            .gap(metrics.spacing(8.))
            .children(tray)
            .child(
                v_flex()
                    .debug_selector(|| "composer-border".to_owned())
                    .w_full()
                    .px(inset.horizontal)
                    .py(inset.vertical)
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary.opacity(0.94))
                    .drag_over::<ExternalPaths>(|style, _, _, cx| {
                        style.border_color(cx.theme().ring)
                    })
                    .children(attachments)
                    .child(
                        div()
                            .debug_selector(|| "composer-input".to_owned())
                            .mx(-inset.editor_horizontal)
                            .mt(inset.editor_top)
                            .capture_any_mouse_down(|event, window, _| {
                                if event.button == MouseButton::Left {
                                    window.activate_window();
                                }
                            })
                            .key_context(match self.send_mode {
                                SendMode::CommandEnter => "SendOnCommand",
                                SendMode::Enter => "SendOnEnter",
                            })
                            .relative()
                            .child(
                                div()
                                    .when(ghost.is_some(), |this| this.key_context("Suggesting"))
                                    .child(
                                        Textarea::new(&self.input)
                                            .with_size(metrics.control_size())
                                            .text_size(px(metrics.body_font_size))
                                            .line_height(px(metrics.body_line_height))
                                            .h(composer_editor_height(metrics))
                                            .appearance(false)
                                            .bordered(false)
                                            .accessibility_id("composer.input")
                                            .aria_label(input_label)
                                            .on_paste(move |item, window, cx| {
                                                paste_target
                                                    .update(cx, |this, cx| {
                                                        this.paste_attachments(item, window, cx)
                                                    })
                                                    .unwrap_or(false)
                                            }),
                                    ),
                            )
                            .children(ghost),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .mt(inset.toolbar_top)
                            .justify_between()
                            .gap(metrics.spacing(8.))
                            .child(
                                h_flex()
                                    .debug_selector(|| "composer-tools".to_owned())
                                    .flex_none()
                                    .ml(inset.glyph_shift)
                                    .child(
                                        icon_button(
                                            "attach-image",
                                            assets::IconName::Paperclip,
                                            "Attach images, PDFs or text files",
                                        )
                                        .disabled(self.busy || self.capture.running)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.choose_images(window, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        icon_button(
                                            "capture-screen",
                                            assets::IconName::Scan,
                                            "Attach a screenshot of this display",
                                        )
                                        .disabled(!self.can_attach())
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                let display =
                                                    halfstep_macos::display_of_window(window);
                                                this.capture_screen(display, cx);
                                            }),
                                        ),
                                    )
                                    .children(self.dictation_button(cx)),
                            )
                            .child(
                                h_flex()
                                    .debug_selector(|| "composer-actions".to_owned())
                                    .min_w_0()
                                    .gap(metrics.spacing(4.))
                                    .child(
                                        h_flex().min_w_0().children(fast_mode).child(model_picker),
                                    )
                                    .when(paused && has_pending, |this| {
                                        this.child(
                                            Button::new("resume")
                                                .ghost()
                                                .with_size(metrics.control_size())
                                                .label("Resume")
                                                .accessibility_id("composer.resume")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.resume(window, cx)
                                                })),
                                        )
                                    })
                                    .when(streaming, |this| {
                                        this.child(
                                            icon_button(
                                                "stop",
                                                assets::IconName::Square,
                                                "Stop reply",
                                            )
                                            .shortcut("cmd-.")
                                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                                        )
                                    })
                                    .child(tooltip(
                                        "send-tooltip",
                                        keys,
                                        ui_kit::sized_like_icon_button(
                                            Button::new("send")
                                                .debug_selector(|| "composer-send".to_owned())
                                                .primary()
                                                .icon(assets::IconName::ArrowUp),
                                            metrics,
                                        )
                                        .disabled(
                                            self.busy
                                                || self.capture.running
                                                || self.engine.is_none()
                                                || !self.has_draft(cx),
                                        )
                                        .accessibility_id("composer.send")
                                        .accessibility_label(send_label)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.submit(ChordRole::Primary, window, cx)
                                            }),
                                        ),
                                    )),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap(metrics.spacing(8.))
                    .child(hint)
                    .child(context_ring(context, metrics, cx)),
            )
            .into_any_element()
    }

    /// The key hint under the composer, with an optional status before it. Keys are
    /// drawn by the UI kit, as keycaps or text per the user's setting.
    pub(super) fn render_key_hint(
        &self,
        id: &'static str,
        items: &[HintItem],
        status: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let entries = items.iter().enumerate().map(|(index, item)| {
            h_flex()
                .flex_none()
                .gap(metrics.spacing(4.))
                .when(index > 0 || status.is_some(), |this| this.child("·"))
                .child(ui_kit::key_hint(item.keystroke, cx))
                .child(item.label)
        });

        let spoken = match (status, items.is_empty()) {
            (Some(status), true) => status.to_owned(),
            (Some(status), false) => format!("{status} · {}", composer_keys::hint_text(items)),
            (None, _) => composer_keys::hint_text(items),
        };

        h_flex()
            .id(id)
            .debug_selector(move || id.to_owned())
            .aria_label(spoken)
            .min_w_0()
            .overflow_hidden()
            .gap(metrics.spacing(4.))
            .text_size(metrics.text(11.))
            .text_color(cx.theme().muted_foreground)
            .when_some(status, |this, status| this.child(status.to_owned()))
            .children(entries)
            .into_any_element()
    }
}

/// The key hint as one line, with keys named per the user's setting, for the send
/// button's tooltip.
fn hint_tooltip(items: &[HintItem], cx: &App) -> String {
    items
        .iter()
        .map(|item| format!("{} {}", ui_kit::key_label(item.keystroke, cx), item.label))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Where the composer's contents sit: the text, the first card and the first
/// toolbar glyph share one leading edge, with a little more room at the sides
/// than above and below.
pub(super) struct ComposerInset {
    pub(super) horizontal: Pixels,
    pub(super) vertical: Pixels,
    /// The editor's own inset, which Kit sets from the control size; the
    /// editor is pulled out by this much so its text starts at `horizontal`.
    pub(super) editor_horizontal: Pixels,
    /// Offset of the editor box, so its text starts `vertical` below the edge
    /// or a fixed gap below the attachment strip.
    editor_top: Pixels,
    toolbar_top: Pixels,
    /// Pulls the toolbar back by how far an icon button's glyph sits inside it.
    glyph_shift: Pixels,
}

impl ComposerInset {
    pub(super) fn new(metrics: UiMetrics, has_attachments: bool) -> Self {
        let size = metrics.control_size();
        let editor_top = if has_attachments {
            (metrics.spacing(6.) - size.input_py()).max(px(0.))
        } else {
            -size.input_py()
        };

        Self {
            horizontal: metrics.spacing(12.),
            vertical: metrics.spacing(10.),
            editor_horizontal: size.input_px(),
            editor_top,
            toolbar_top: (metrics.spacing(4.) - size.input_py()).max(px(0.)),
            glyph_shift: -(crate::ui_kit::icon_button_size(metrics)
                - crate::ui_kit::icon_glyph_size(metrics))
                / 2.,
        }
    }
}

/// Room for three lines of typed text, two when compact, plus the editor's inset.
fn composer_editor_height(metrics: UiMetrics) -> Pixels {
    let lines = match metrics.density {
        Density::Comfortable => 3.,
        Density::Compact => 2.,
    };

    px(metrics.body_line_height) * lines + metrics.control_size().input_py() * 2.
}
