//! The expanded panel's header and the collapsed pill, including their drag targets.

use gpui_kit::component::{
    ActiveTheme, FocusableExt, Icon, Sizable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    h_flex,
};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, Window,
    assets, div, prelude::*,
};

use crate::{
    Halfstep, app_assets, appearance::UiMetrics, chat_view::ReplyCue, settings::Density,
    ui_kit::icon_button,
};

impl Halfstep {
    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let chat = (!self.settings_open).then(|| self.chat.update(cx, |chat, cx| chat.header(cx)));
        let primary_action = if self.settings_open {
            icon_button(
                "close-settings",
                assets::IconName::MessageSquare,
                "Back to conversation",
            )
            .shortcut("cmd-,")
            .on_click(cx.listener(|this, _, window, cx| this.close_settings(window, cx)))
            .into_any_element()
        } else {
            icon_button("settings", assets::IconName::Settings2, "Settings")
                .shortcut("cmd-,")
                .on_click(cx.listener(|this, _, window, cx| this.open_settings(None, window, cx)))
                .into_any_element()
        };
        let collapse_action = icon_button("hide", assets::IconName::Minus, "Collapse to overlay")
            .shortcut("cmd-h")
            .on_click(cx.listener(|this, _, window, cx| this.collapse(window, cx)))
            .into_any_element();

        match chat {
            Some(chat) => panel_header_with(
                Some(chat.title),
                Some(chat.actions),
                [primary_action, collapse_action],
                cx,
            ),
            None => panel_header(Some("Settings"), [primary_action, collapse_action], cx),
        }
    }

    pub(super) fn render_pill(&self, cx: &mut Context<Self>) -> AnyElement {
        let open =
            Button::new("expand-overlay").on_click(cx.listener(|this, event, window, cx| {
                let activate = this.pill_pointer.update(cx, |state, _| {
                    state.finish_click(event, window.bounds().origin)
                });

                if activate {
                    this.reveal(window, cx);
                }
            }));

        collapsed_pill(open, self.pill_reply.cue(), cx)
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if event.button != MouseButton::Left {
                    return;
                }

                this.pill_pointer.update(cx, |state, _| {
                    state.begin(window.bounds().origin, event.position);
                });
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if !event.dragging() {
                    return;
                }

                let start_move = this.pill_pointer.update(cx, |state, _| {
                    state.observe_window_origin(window.bounds().origin);
                    state.begin_window_move(event.position)
                });
                if start_move {
                    window.start_window_move();
                }
            }))
            .into_any_element()
    }
}

pub(super) fn panel_header(
    title: Option<&'static str>,
    actions: [AnyElement; 2],
    cx: &App,
) -> AnyElement {
    panel_header_with(title.map(gpui_kit::SharedString::from), None, actions, cx)
}

/// The panel's header row: the logo and a title, which drag the window, then
/// `chat_actions` and the window's own two buttons at the trailing end.
fn panel_header_with(
    title: Option<gpui_kit::SharedString>,
    chat_actions: Option<AnyElement>,
    actions: [AnyElement; 2],
    cx: &App,
) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let [primary_action, collapse_action] = actions;
    let has_chat_actions = chat_actions.is_some();
    let start_move =
        |_: &gpui_kit::MouseDownEvent, window: &mut Window, _: &mut App| window.start_window_move();

    h_flex()
        .debug_selector(|| "panel-header".to_owned())
        .h(metrics.text(if metrics.density == Density::Compact {
            38.
        } else {
            44.
        }))
        .flex_shrink_0()
        .w_full()
        .px(metrics.panel_gutter())
        .gap(metrics.spacing(8.))
        .font_family(cx.theme().font_family.clone())
        .text_size(metrics.text(14.))
        .line_height(metrics.text(20.))
        .text_color(cx.theme().foreground)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .gap(metrics.spacing(8.))
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, start_move)
                        .child(
                            gpui_kit::svg()
                                .debug_selector(|| "panel-header-logo".to_owned())
                                .path(app_assets::BRAND_MARK)
                                .text_color(cx.theme().primary)
                                .size(metrics.text(20.))
                                .flex_shrink_0(),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .on_mouse_down(MouseButton::Left, start_move)
                        .children(title.map(|title| {
                            div()
                                .debug_selector(|| "panel-header-title".to_owned())
                                .min_w_0()
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title)
                        })),
                ),
        )
        .children(chat_actions)
        .child(
            h_flex()
                .debug_selector(|| "panel-header-actions".to_owned())
                .h_full()
                .flex_shrink_0()
                .gap(metrics.text(4.))
                .justify_end()
                .child(
                    h_flex()
                        .debug_selector(|| "panel-header-primary".to_owned())
                        .when(has_chat_actions, |slot| slot.ml(metrics.spacing(12.)))
                        .h_full()
                        .flex_shrink_0()
                        .justify_end()
                        .child(primary_action),
                )
                .child(
                    h_flex()
                        .debug_selector(|| "panel-header-collapse".to_owned())
                        .h_full()
                        .flex_shrink_0()
                        .child(collapse_action),
                ),
        )
        .into_any_element()
}

fn collapsed_pill(open: Button, cue: Option<ReplyCue>, cx: &App) -> gpui_kit::Div {
    let metrics = UiMetrics::read(cx);
    let (label, badge) = match cue {
        None => ("Open Halfstep", None),
        Some(ReplyCue::Running) => (
            "Open Halfstep, reply in progress",
            Some(assets::IconName::CircleEllipsis),
        ),
        Some(ReplyCue::Finished) => (
            "Open Halfstep, reply finished",
            Some(assets::IconName::CircleCheck),
        ),
        Some(ReplyCue::Failed) => (
            "Open Halfstep, reply failed",
            Some(assets::IconName::CircleAlert),
        ),
    };
    let logo = div()
        .debug_selector(|| "pill-logo".to_owned())
        .relative()
        .size(metrics.text(18.))
        .flex_shrink_0()
        .child(
            Icon::default()
                .path(app_assets::BRAND_MARK)
                .text_color(cx.theme().primary)
                .size(metrics.text(18.)),
        )
        .when_some(badge, |logo, glyph| {
            let color = if cue == Some(ReplyCue::Failed) {
                cx.theme().danger
            } else {
                cx.theme().foreground
            };
            logo.child(
                h_flex()
                    .debug_selector(|| "pill-badge".to_owned())
                    .absolute()
                    .right(-metrics.text(5.))
                    .bottom(-metrics.text(5.))
                    .size(metrics.text(14.))
                    .justify_center()
                    .rounded_full()
                    .bg(cx.theme().background)
                    .child(Icon::new(glyph).text_color(color).size(metrics.text(12.))),
            )
        });

    h_flex()
        .size_full()
        .px(metrics.text(4.))
        .child(
            h_flex()
                .debug_selector(|| "pill-grip".to_owned())
                .w(metrics.text(20.))
                .h_full()
                .flex_shrink_0()
                .justify_center()
                .cursor_move()
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.start_window_move();
                })
                .child(
                    Icon::new(assets::IconName::GripVertical)
                        .text_color(cx.theme().muted_foreground)
                        .size(metrics.text(14.)),
                ),
        )
        .child(
            h_flex()
                .debug_selector(|| "pill-open".to_owned())
                .flex_1()
                .h_full()
                .child(
                    open.custom(ButtonCustomVariant::new(cx))
                        .focus_ring(false)
                        .small()
                        .size_full()
                        .accessibility_id("pill.open")
                        .accessibility_label(label)
                        .child(logo),
                ),
        )
}

#[cfg(test)]
mod header_layout_tests {
    use super::{UiMetrics, icon_button, panel_header};
    use crate::settings::Density;
    use gpui_kit::component::{Theme, v_flex};
    use gpui_kit::{
        Bounds, Context, FontWeight, Pixels, Render, TestAppContext, VisualTestContext, Window,
        assets, div, prelude::*, px, size,
    };

    struct HeaderHarness {
        title: Option<&'static str>,
        content_height: Pixels,
        surrounding_font_size: Pixels,
    }

    impl Render for HeaderHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let primary = if self.title.is_none() {
                icon_button("settings", assets::IconName::Settings2, "Settings").into_any_element()
            } else {
                icon_button("done", assets::IconName::MessageSquare, "Back").into_any_element()
            };

            v_flex()
                .size_full()
                .text_size(self.surrounding_font_size)
                .line_height(self.surrounding_font_size * 2.)
                .font_weight(FontWeight::BOLD)
                .child(panel_header(
                    self.title,
                    [
                        primary,
                        icon_button("collapse", assets::IconName::Minus, "Collapse")
                            .into_any_element(),
                    ],
                    cx,
                ))
                .child(
                    v_flex()
                        .id("scrolling-content")
                        .debug_selector(|| "header-test-viewport".to_owned())
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .debug_selector(|| "header-test-content".to_owned())
                                .h(self.content_height)
                                .flex_shrink_0(),
                        ),
                )
        }
    }

    fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
        cx.debug_bounds(selector).expect("header element laid out")
    }

    #[gpui::test]
    fn header_geometry_stays_fixed_across_screens_and_overflow(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        for density in [Density::Comfortable, Density::Compact] {
            for body_font_size in [14., 32.] {
                cx.update(|cx| {
                    cx.set_global(UiMetrics {
                        density,
                        body_font_size,
                        ..UiMetrics::default()
                    });
                    Theme::update(cx, |theme| theme.font_size = px(body_font_size));
                });
                let (window, view) =
                    crate::test_support::open_window(cx, Some(size(px(440.), px(460.))), |_, _| {
                        HeaderHarness {
                            title: None,
                            content_height: px(80.),
                            surrounding_font_size: px(14.),
                        }
                    });
                let mut window_cx = VisualTestContext::from_window(window, cx);
                window_cx.update(|window, cx| window.draw(cx).clear(cx));
                let header = bounds(&mut window_cx, "panel-header");
                let logo = bounds(&mut window_cx, "panel-header-logo");
                assert!(
                    window_cx.debug_bounds("panel-header-title").is_none(),
                    "the conversation header shows only the mark"
                );
                let primary = bounds(&mut window_cx, "panel-header-primary");
                let collapse = bounds(&mut window_cx, "panel-header-collapse");
                let actions = bounds(&mut window_cx, "panel-header-actions");
                let action_gap = collapse.left() - primary.right();
                let scale = body_font_size / 14.;
                assert!(
                    (px(4. * scale).round()..=px(6. * scale).round()).contains(&action_gap),
                    "rendered header controls must remain closely spaced: {action_gap:?}"
                );

                let mut title: Option<Bounds<Pixels>> = None;
                for (screen, ambient_size) in [("Settings", 22.), ("Connections", 12.)] {
                    window_cx.update(|_, cx| {
                        view.update(cx, |view, cx| {
                            view.title = Some(screen);
                            view.content_height = px(2000.);
                            view.surrounding_font_size = px(ambient_size);
                            cx.notify();
                        });
                    });
                    window_cx.update(|window, cx| window.draw(cx).clear(cx));

                    assert_eq!(bounds(&mut window_cx, "panel-header"), header);
                    assert_eq!(bounds(&mut window_cx, "panel-header-logo"), logo);
                    assert_eq!(bounds(&mut window_cx, "panel-header-primary"), primary);
                    assert_eq!(bounds(&mut window_cx, "panel-header-collapse"), collapse);
                    assert_eq!(bounds(&mut window_cx, "panel-header-actions"), actions);
                    let next_title = bounds(&mut window_cx, "panel-header-title");
                    assert!(
                        next_title.left() > logo.right(),
                        "the title follows the mark"
                    );
                    if let Some(title) = title {
                        assert_eq!(next_title.origin, title.origin);
                        assert_eq!(next_title.size.height, title.size.height);
                    }
                    title = Some(next_title);
                    assert!(
                        bounds(&mut window_cx, "header-test-content").size.height
                            > bounds(&mut window_cx, "header-test-viewport").size.height
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod pill_layout_tests {
    use super::{ReplyCue, UiMetrics, collapsed_pill};
    use gpui_kit::component::button::Button;
    use gpui_kit::{
        Context, Render, TestAppContext, VisualTestContext, Window, prelude::*, px, size,
    };
    use halfstep_macos::PanelSize;

    #[derive(Default)]
    struct PillHarness {
        cue: Option<ReplyCue>,
        opens: usize,
    }

    impl Render for PillHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let open = Button::new("expand-overlay")
                .on_click(cx.listener(|this, _, _, _| this.opens += 1));
            collapsed_pill(open, self.cue, cx)
        }
    }

    /// Allow a pixel of height difference when the window snaps fractional sizes to device pixels.
    #[gpui::test]
    fn collapsed_pill_fits_grip_and_logo_inside_the_scaled_overlay(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        for body_font_size in [14., 32.] {
            let metrics = UiMetrics {
                body_font_size,
                ..UiMetrics::default()
            };
            let scale = metrics.text_scale();
            let overlay = size(
                px(PanelSize::COLLAPSED.width as f32 * scale),
                px(PanelSize::COLLAPSED.height as f32 * scale),
            );
            cx.set_global(metrics);
            let (window, view) =
                crate::test_support::open_window(cx, Some(overlay), |_, _| PillHarness::default());
            let mut window_cx = VisualTestContext::from_window(window, cx);
            window_cx.update(|window, cx| window.draw(cx).clear(cx));

            let grip = window_cx.debug_bounds("pill-grip").expect("grip laid out");
            let open = window_cx.debug_bounds("pill-open").expect("open laid out");

            assert!(grip.left() > px(0.), "grip keeps an inset: {grip:?}");
            assert!(
                grip.right() <= open.left(),
                "grip and open must not overlap"
            );
            assert!(
                open.right() < overlay.width,
                "open action must fit inside the overlay: {open:?} in {overlay:?}"
            );
            let full_height = overlay.height - px(1.)..=overlay.height + px(1.);
            assert!(
                full_height.contains(&grip.size.height),
                "grip fills height: {grip:?}"
            );
            assert!(
                full_height.contains(&open.size.height),
                "open fills height: {open:?}"
            );
            assert!(
                open.size.width >= px(36. * scale),
                "open action keeps a comfortable hit area: {open:?}"
            );
            let logo = window_cx.debug_bounds("pill-logo").expect("logo laid out");
            assert!(window_cx.debug_bounds("pill-badge").is_none());
            for cue in [ReplyCue::Running, ReplyCue::Finished, ReplyCue::Failed] {
                let before = window_cx.update(|window, cx| window.focused(cx));
                view.update(&mut window_cx, |view, cx| {
                    view.cue = Some(cue);
                    cx.notify();
                });
                window_cx.update(|window, cx| window.draw(cx).clear(cx));
                assert_eq!(window_cx.debug_bounds("pill-grip"), Some(grip));
                assert_eq!(window_cx.debug_bounds("pill-open"), Some(open));
                assert_eq!(window_cx.debug_bounds("pill-logo"), Some(logo));
                let badge = window_cx
                    .debug_bounds("pill-badge")
                    .expect("badge laid out");
                assert!(badge.left() < logo.right() && badge.right() > logo.right());
                assert!(badge.top() < logo.bottom() && badge.bottom() > logo.bottom());
                assert!(badge.right() < open.right() && badge.bottom() < open.bottom());
                assert_eq!(window_cx.update(|window, cx| window.focused(cx)), before);
                window_cx.simulate_click(badge.center(), Default::default());
            }
            assert_eq!(view.read_with(&window_cx, |view, _| view.opens), 3);
        }
    }
}
