//! Halfstep's small layer over GPUI Kit: the few shared pieces that give every
//! screen the same icon buttons, shortcut hints, and screen entrance.
//!
//! They set sizes and tokens on Kit components and add the little behavior Kit
//! lacks: copy feedback timing, entrance motion, and the keyboard-focus ring.

use std::time::Duration;

use gpui_kit::base::animation::cubic_bezier;
use gpui_kit::base::spring;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable, Size,
    button::{Button, ButtonCustomVariant, ButtonGroup, ButtonRounded, ButtonVariants},
    h_flex,
    kbd::Kbd,
    v_flex,
};
use gpui_kit::{
    Animation, AnimationExt, AnyElement, App, ClickEvent, ClipboardItem, ElementId, Entity,
    FocusHandle, FontWeight, Half, Hsla, IntoElement, Keystroke, Pixels, SharedString,
    Transformation, Window, assets, div, hsla, prelude::*, px, relative, size,
};

use crate::{
    appearance::UiMetrics,
    settings::{Density, KeyLabels},
    tooltips,
};

/// A screen's entrance; long enough to read as continuity, short enough that
/// switching screens never waits on it.
const SCREEN_ENTER: Duration = Duration::from_millis(180);

/// How far an entering screen rises into place. Reduce Motion keeps only the fade.
const SCREEN_TRAVEL: Pixels = px(6.);
/// How far a tab's content slides in sideways: enough to read as a direction,
/// short enough that the outgoing tab, removed at once, isn't missed.
const TAB_TRAVEL: Pixels = px(24.);

/// Kit sizes an icon at three quarters of an explicitly sized button.
const KIT_ICON_RATIO: f32 = 0.75;

/// How long a copy button shows its check before it can copy again.
const COPIED_FOR: Duration = Duration::from_millis(1400);

/// A strong ease-out: responsive at the start, settled at the end.
pub(crate) fn ease_out() -> impl Fn(f32) -> f32 {
    cubic_bezier(0.23, 1., 0.32, 1.)
}

/// Whether `rope` holds only whitespace, without materializing it into a `String`.
pub(crate) fn rope_is_blank(rope: &gpui_kit::base::input::Rope) -> bool {
    rope.chunks().all(|chunk| chunk.trim().is_empty())
}

/// Byte length of `rope` with leading and trailing whitespace trimmed, without
/// materializing the full buffer into a `String`.
pub(crate) fn rope_trimmed_len(rope: &gpui_kit::base::input::Rope) -> usize {
    let mut start = 0usize;
    let mut found_non_ws = false;
    for chunk in rope.chunks() {
        let trimmed = chunk.trim_start();
        start += chunk.len() - trimmed.len();
        if !trimmed.is_empty() {
            found_non_ws = true;
            break;
        }
    }
    if !found_non_ws {
        return 0;
    }

    let mut trailing = 0usize;
    for chunk in rope.chunks() {
        let trimmed = chunk.trim_end();
        if trimmed.is_empty() {
            trailing += chunk.len();
        } else {
            trailing = chunk.len() - trimmed.len();
        }
    }

    rope.len().saturating_sub(start + trailing)
}

/// The square hit area of every icon-only button, scaled with text size.
pub(crate) fn icon_button_size(metrics: UiMetrics) -> Pixels {
    metrics.text(match metrics.density {
        Density::Comfortable => 26.,
        Density::Compact => 22.,
    })
}

pub(crate) fn icon_glyph_size(metrics: UiMetrics) -> Pixels {
    metrics.text(match metrics.density {
        Density::Comfortable => 14.,
        Density::Compact => 12.,
    })
}

/// The fill under a hovered icon button: a light veil in dark mode and a dark one
/// in light mode, so it reads on the translucent panel whatever is behind it.
/// Kit's ghost hover is a flat surface color that nearly matches the panel.
pub(crate) fn hover_fill(cx: &App) -> Hsla {
    veil(0.09, 0.06, cx)
}

/// The fill under a pressed icon button, a step stronger than [`hover_fill`].
pub(crate) fn pressed_fill(cx: &App) -> Hsla {
    veil(0.15, 0.11, cx)
}

/// White at `dark` or black at `light` opacity, stronger under Increase Contrast.
pub(crate) fn veil(dark: f32, light: f32, cx: &App) -> Hsla {
    let contrast = if UiMetrics::read(cx).increase_contrast {
        1.8
    } else {
        1.
    };

    if cx.theme().is_dark() {
        hsla(0., 0., 1., dark * contrast)
    } else {
        hsla(0., 0., 0., light * contrast)
    }
}

/// Kit's ghost button with [`hover_fill`] and [`pressed_fill`].
fn quiet(button: Button, cx: &App) -> Button {
    quiet_in(button, cx.theme().secondary_foreground, cx)
}

/// [`quiet`] with its glyph in `foreground`.
fn quiet_in(button: Button, foreground: Hsla, cx: &App) -> Button {
    button.custom(
        ButtonCustomVariant::new(cx)
            .foreground(foreground)
            .hover(hover_fill(cx))
            .active(pressed_fill(cx)),
    )
}

/// Gives any Kit icon-only button, such as the filled send button, the hit area
/// and glyph of [`icon_button`].
pub(crate) fn sized_like_icon_button(button: Button, metrics: UiMetrics) -> Button {
    let size = icon_button_size(metrics);

    // Kit derives the glyph from the button size; the hit area is set after. Icon
    // buttons are circles, so hover and press fills read as deliberate shapes.
    button
        .with_size(Size::Size(icon_glyph_size(metrics) / KIT_ICON_RATIO))
        .size(size)
        .rounded(ButtonRounded::Size(size / 2.))
}

/// Gives a labeled button that sits in a row of icon buttons, such as the
/// composer's model picker, their height and fully rounded ends.
pub(crate) fn sized_like_icon_row(button: Button, metrics: UiMetrics) -> Button {
    let size = icon_button_size(metrics);

    button.h(size).rounded(ButtonRounded::Size(size / 2.))
}

/// An icon button that switches something on and off, such as fast mode: the size,
/// circle and hover fill of [`icon_button`], its glyph in the primary text color
/// while on and secondary while off. Pass the on and off glyphs as `icon`.
pub(crate) fn toggle_icon_button(
    id: impl Into<ElementId>,
    icon: Icon,
    on: bool,
    cx: &App,
) -> Button {
    let foreground = if on {
        cx.theme().foreground
    } else {
        cx.theme().secondary_foreground
    };

    sized_like_icon_button(
        quiet_in(Button::new(id), foreground, cx)
            .icon(icon)
            .toggled(on),
        UiMetrics::read(cx),
    )
}

/// An icon button that opens a menu: the size, glyph and hover fill of
/// [`icon_button`], ready for Kit's `dropdown_menu`. Callers add the tooltip.
pub(crate) fn menu_trigger(
    id: impl Into<ElementId>,
    icon: assets::IconName,
    label: &'static str,
    cx: &App,
) -> Button {
    sized_like_icon_button(
        quiet(Button::new(id), cx)
            .icon(Icon::new(icon))
            .accessibility_label(label),
        UiMetrics::read(cx),
    )
}

pub(crate) fn icon_button(
    id: impl Into<ElementId>,
    icon: assets::IconName,
    label: &'static str,
) -> IconButton {
    let id = id.into();

    IconButton {
        id: id.clone(),
        label,
        shortcut: None,
        button: Button::new(id)
            .icon(Icon::new(icon))
            .accessibility_label(label),
    }
}

/// A ghost icon button whose label also shows as its tooltip. All icon-only
/// actions share its size, glyph, hover fill, and radius.
#[derive(IntoElement)]
pub(crate) struct IconButton {
    id: ElementId,
    label: &'static str,
    shortcut: Option<&'static str>,
    button: Button,
}

impl IconButton {
    /// Names the action's keyboard shortcut in its tooltip, spelled per the key
    /// label setting. `keystroke` uses GPUI's form, such as `cmd-,`.
    pub(crate) fn shortcut(mut self, keystroke: &'static str) -> Self {
        self.shortcut = Some(keystroke);
        self
    }

    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.button = self.button.disabled(disabled);
        self
    }

    /// Shows the button pressed, for the screen it opened.
    pub(crate) fn selected(mut self, selected: bool) -> Self {
        self.button = self.button.selected(selected);
        self
    }

    pub(crate) fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.button = self.button.on_click(handler);
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let button = sized_like_icon_button(quiet(self.button, cx), UiMetrics::read(cx));

        let tooltip = match self.shortcut {
            Some(keystroke) => format!("{} ({})", self.label, key_label(keystroke, cx)),
            None => self.label.to_owned(),
        };

        tooltips::tooltip(self.id, tooltip, button)
    }
}

/// An icon button that copies text and confirms it: the copy glyph turns into a
/// check that springs slightly larger for [`COPIED_FOR`], and the tooltip and
/// accessibility label say it was copied. Message and code-block copies share it,
/// in secondary text color, so it never competes with the text it copies.
pub(crate) fn copy_button(
    id: impl Into<ElementId>,
    label: &'static str,
    copied_label: &'static str,
    text: impl Fn(&App) -> String + 'static,
) -> CopyButton {
    CopyButton {
        id: id.into(),
        label,
        copied_label,
        text: Box::new(text),
        focus: None,
    }
}

#[derive(IntoElement)]
pub(crate) struct CopyButton {
    id: ElementId,
    label: &'static str,
    copied_label: &'static str,
    text: Box<dyn Fn(&App) -> String>,
    focus: Option<FocusHandle>,
}

impl CopyButton {
    /// Focuses through the caller's `handle`, so the caller can tell when the
    /// button holds keyboard focus.
    pub(crate) fn track_focus(mut self, handle: &FocusHandle) -> Self {
        self.focus = Some(handle.clone());
        self
    }
}

#[derive(Default)]
struct CopyState {
    copied: bool,
    hovered: bool,
    /// Ends the copied state; replaced by a later copy, dropped with the button.
    reset: Option<gpui_kit::Task<()>>,
}

impl RenderOnce for CopyButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(self.id.clone(), cx, |_, _| CopyState::default());
        let (copied, hovered) = {
            let state = state.read(cx);
            (state.copied, state.hovered)
        };
        let target = if copied {
            1.12
        } else if hovered {
            1.06
        } else {
            1.
        };
        let motion = cx.theme().motion_tokens().spring_control;
        let scale: f32 = spring(
            ElementId::from((self.id.clone(), "scale")),
            target,
            motion,
            window,
            cx,
        );
        let label = if copied {
            self.copied_label
        } else {
            self.label
        };
        let text = self.text;
        let click_state = state.clone();
        let button = sized_like_icon_button(
            quiet_in(
                Button::new(self.id.clone()),
                cx.theme().muted_foreground,
                cx,
            )
            .icon(
                Icon::new(if copied {
                    assets::IconName::Check
                } else {
                    assets::IconName::Copy
                })
                .transform(Transformation::scale(size(scale, scale))),
            )
            .accessibility_label(label)
            .when_some(self.focus, |button, focus| button.track_focus(&focus))
            .on_click(move |_, _, cx| copy(&click_state, text(cx), cx)),
            UiMetrics::read(cx),
        );

        tooltips::tooltip(self.id, SharedString::from(label), button).on_hover(
            move |hovered, _, cx| {
                state.update(cx, |state, cx| {
                    state.hovered = *hovered;
                    cx.notify();
                });
            },
        )
    }
}

/// Writes `text` to the clipboard and shows `state` as copied for [`COPIED_FOR`].
fn copy(state: &Entity<CopyState>, text: String, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    let reset_state = state.downgrade();
    let reset = cx.spawn(async move |cx| {
        cx.background_executor().timer(COPIED_FOR).await;
        let _ = reset_state.update(cx, |state, cx| {
            state.copied = false;
            cx.notify();
        });
    });
    state.update(cx, |state, cx| {
        state.copied = true;
        state.reset = Some(reset);
        cx.notify();
    });
}

/// A settings row's Copy button: an outline button at the control size that
/// copies `text` and reads "Copied" for [`COPIED_FOR`], like [`copy_button`].
pub(crate) fn copy_text_button(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
) -> CopyTextButton {
    CopyTextButton {
        id: id.into(),
        text: text.into(),
    }
}

#[derive(IntoElement)]
pub(crate) struct CopyTextButton {
    id: ElementId,
    text: SharedString,
}

impl RenderOnce for CopyTextButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(self.id.clone(), cx, |_, _| CopyState::default());
        let copied = state.read(cx).copied;
        let text = self.text;

        Button::new(self.id)
            .outline()
            .with_size(UiMetrics::read(cx).control_size())
            .label(if copied { "Copied" } else { "Copy" })
            .on_click(move |_, _, cx| copy(&state, text.to_string(), cx))
    }
}

/// A keyboard shortcut drawn as a key cap, `⌘⇧⏎` or `Cmd Shift Enter` per the
/// key label setting. `keystroke` uses GPUI's form, such as `cmd-shift-enter`.
pub(crate) fn key_hint(keystroke: &'static str, cx: &App) -> AnyElement {
    match Keystroke::parse(keystroke) {
        Ok(stroke) => keystroke_hint(&stroke, cx),
        Err(_) => key_cap(keystroke.to_owned(), cx),
    }
}

/// The text of [`key_hint`], for tooltips and accessibility labels.
pub(crate) fn key_label(keystroke: &'static str, cx: &App) -> String {
    match Keystroke::parse(keystroke) {
        Ok(stroke) => keystroke_label(&stroke, cx),
        Err(_) => keystroke.to_owned(),
    }
}

/// [`key_hint`] for a keystroke known only at run time, such as a recorded shortcut.
pub(crate) fn keystroke_hint(stroke: &Keystroke, cx: &App) -> AnyElement {
    match UiMetrics::read(cx).key_labels {
        KeyLabels::Symbols => Kbd::new(stroke.clone()).into_any_element(),
        KeyLabels::Text => key_cap(text_label(stroke), cx),
    }
}

/// A keystroke as a field's value, such as a recorded shortcut: plain text in the
/// primary color at the field's size, spelled per the key label setting. Key caps
/// are for hints; inside a field they read small and dim.
pub(crate) fn keystroke_value(stroke: &Keystroke, cx: &App) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let label = keystroke_label(stroke, cx);
    let row = h_flex()
        .text_color(cx.theme().foreground)
        .whitespace_nowrap();

    match metrics.key_labels {
        // Symbols set tight; a little room between them reads like the menu bar.
        // GPUI has no letter spacing, so each symbol is its own run.
        KeyLabels::Symbols => row
            .gap(metrics.spacing(2.))
            .children(label.chars().map(|symbol| div().child(symbol.to_string())))
            .into_any_element(),
        KeyLabels::Text => row.child(label).into_any_element(),
    }
}

/// The text of [`keystroke_hint`], for accessibility labels.
pub(crate) fn keystroke_label(stroke: &Keystroke, cx: &App) -> String {
    match UiMetrics::read(cx).key_labels {
        KeyLabels::Symbols => Kbd::format(stroke),
        KeyLabels::Text => text_label(stroke),
    }
}

/// Spells a keystroke in words, modifiers in macOS order (Control, Option,
/// Shift, Command).
fn text_label(stroke: &Keystroke) -> String {
    let modifiers = [
        (stroke.modifiers.control, "Ctrl"),
        (stroke.modifiers.alt, "Option"),
        (stroke.modifiers.shift, "Shift"),
        (stroke.modifiers.platform, "Cmd"),
    ];
    let key = match stroke.key.as_str() {
        "enter" => "Enter".to_owned(),
        "escape" => "Esc".to_owned(),
        "backspace" | "delete" => "Delete".to_owned(),
        "space" => "Space".to_owned(),
        "tab" => "Tab".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        key => {
            let mut chars = key.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        }
    };

    modifiers
        .into_iter()
        .filter_map(|(held, name)| held.then_some(name))
        // A recorder shows held modifiers before any key, so the key may be empty.
        .chain((!key.is_empty()).then_some(key.as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A key cap with Kit's `Kbd` look holding arbitrary text.
fn key_cap(text: String, cx: &App) -> AnyElement {
    let theme = cx.theme();

    div()
        .text_color(theme.muted_foreground)
        .bg(theme.tokens.muted)
        .py_0p5()
        .px_1()
        .min_w_5()
        .text_center()
        .rounded(theme.radius.half())
        .line_height(relative(1.))
        .text_xs()
        .flex_shrink_0()
        .whitespace_nowrap()
        .child(text)
        .into_any_element()
}

/// How long a new message takes to settle into the transcript.
pub(crate) const MESSAGE_ENTER: Duration = Duration::from_millis(200);

/// Fades a newly added transcript row in as it rises a few points into place.
/// `element` must be positioned (`relative`). Reduce Motion keeps only the fade.
pub(crate) fn message_enter<E>(id: impl Into<ElementId>, element: E, cx: &App) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    let travel = if cx.reduce_motion() { px(0.) } else { px(4.) };

    element
        .with_animation(
            id,
            Animation::new(MESSAGE_ENTER).with_easing(ease_out()),
            move |element, delta| element.opacity(delta).top(travel * (1. - delta)),
        )
        .into_any_element()
}

/// Fades a screen in as it rises a few points into place, the first time it is
/// drawn after another screen (or the collapsed overlay) stood in its place.
/// Each screen passes its own `id`: GPUI keeps an animation's progress only
/// while its element stays on screen, so returning to a screen replays it and
/// a redraw does not. The outgoing screen is removed at once, so nothing is
/// laid out twice; Reduce Motion keeps only the fade.
pub(crate) fn screen_enter(
    id: impl Into<ElementId>,
    screen: impl IntoElement,
    cx: &App,
) -> AnyElement {
    screen_enter_from(id, EnterFrom::Below, screen, cx)
}

/// How long content takes to leave: shorter than its entrance, so dismissal
/// never lags.
pub(crate) const LEAVE: Duration = Duration::from_millis(150);

/// Fades `content` out as it sinks a few points, the reverse of
/// [`screen_enter`]; the caller removes it after [`LEAVE`]. Reduce Motion keeps
/// only the fade.
pub(crate) fn leave_below(
    id: impl Into<ElementId>,
    content: impl IntoElement,
    cx: &App,
) -> AnyElement {
    let travel = if cx.reduce_motion() {
        px(0.)
    } else {
        SCREEN_TRAVEL
    };

    div()
        .relative()
        .child(content)
        .with_animation(
            id,
            Animation::new(LEAVE).with_easing(ease_out()),
            move |element, delta| element.opacity(1. - delta).top(travel * delta),
        )
        .into_any_element()
}

/// Where entering content comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnterFrom {
    /// Rises into place: a screen opening.
    Below,
    /// Slides in from the left: moving to a tab on the left.
    Left,
    /// Slides in from the right: moving to a tab on the right.
    Right,
}

impl EnterFrom {
    /// The way to enter when moving from tab `from` to tab `to`, by position.
    pub(crate) fn between(from: usize, to: usize) -> Self {
        match to.cmp(&from) {
            std::cmp::Ordering::Less => Self::Left,
            std::cmp::Ordering::Greater => Self::Right,
            std::cmp::Ordering::Equal => Self::Below,
        }
    }
}

/// `screen_enter`, entering from `from`. A sideways slide is clipped to the
/// screen's own bounds, so it never shows past the panel edge; Reduce Motion
/// keeps only the fade.
pub(crate) fn screen_enter_from(
    id: impl Into<ElementId>,
    from: EnterFrom,
    screen: impl IntoElement,
    cx: &App,
) -> AnyElement {
    let (top, left) = match (cx.reduce_motion(), from) {
        (true, _) => (px(0.), px(0.)),
        (false, EnterFrom::Below) => (SCREEN_TRAVEL, px(0.)),
        (false, EnterFrom::Left) => (px(0.), -TAB_TRAVEL),
        (false, EnterFrom::Right) => (px(0.), TAB_TRAVEL),
    };

    let entering = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .relative()
        .child(screen)
        .with_animation(
            id,
            Animation::new(SCREEN_ENTER).with_easing(ease_out()),
            move |element, delta| {
                let rest = 1. - delta;

                element.opacity(delta).top(top * rest).left(left * rest)
            },
        );
    if from == EnterFrom::Below {
        return entering.into_any_element();
    }

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_hidden()
        .child(entering)
        .into_any_element()
}

/// Settings sections: a Title Case header over rows split by hairline dividers.
pub(crate) fn settings_section(
    title: &'static str,
    rows: impl IntoIterator<Item = impl IntoElement>,
    cx: &App,
) -> AnyElement {
    let metrics = UiMetrics::read(cx);

    v_flex()
        .w_full()
        .child(
            div()
                .pb(metrics.spacing(2.))
                .text_sm()
                .line_height(gpui_kit::relative(1.3))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .children(rows.into_iter().enumerate().map(|(index, row)| {
            div()
                .w_full()
                .when(index > 0, |this| {
                    this.border_t_1().border_color(cx.theme().border)
                })
                .child(row)
        }))
        .into_any_element()
}

/// How much of a text field's `limit` its `bytes` use, as "1.2 / 32 KB". It always
/// shows, so the row never shifts, and turns to the danger color once over.
pub(crate) fn size_counter(bytes: usize, limit: usize, cx: &App) -> AnyElement {
    let over = bytes > limit;
    let label = size_counter_label(bytes, limit);

    div()
        .flex_shrink_0()
        .text_xs()
        .text_color(if over {
            cx.theme().danger
        } else {
            cx.theme().muted_foreground
        })
        .child(label)
        .into_any_element()
}

fn size_counter_label(bytes: usize, limit: usize) -> String {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a few hundred kilobytes at most, shown to one decimal"
    )]
    let used = bytes as f64 / 1024.;

    format!("{used:.1} / {} KB", limit / 1024)
}

/// One settings row: a sentence-case label and its description on the left, the
/// control on the right. The label keeps a readable minimum width and wraps its
/// description; when the panel is too narrow for both, the control moves under the
/// label instead of being clipped. Wide controls (sliders, fields, recorders) are
/// added as children below.
pub(crate) fn setting_row(
    title: &'static str,
    description: impl IntoElement,
    control: Option<AnyElement>,
    cx: &App,
) -> gpui_kit::Div {
    let metrics = UiMetrics::read(cx);

    v_flex()
        .w_full()
        .py(metrics.spacing(10.))
        .gap(metrics.spacing(8.))
        .child(
            h_flex()
                .w_full()
                .flex_wrap()
                .justify_between()
                .gap(metrics.spacing(12.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(metrics.text(180.))
                        .gap(metrics.spacing(2.))
                        // The panel's body line height would double-space these sizes.
                        .child(
                            div()
                                .text_sm()
                                .line_height(gpui_kit::relative(1.3))
                                .font_weight(FontWeight::MEDIUM)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(gpui_kit::relative(1.4))
                                .text_color(cx.theme().muted_foreground)
                                .child(description),
                        ),
                )
                .children(control.map(|control| h_flex().flex_shrink_0().child(control))),
        )
}

/// A read-only fact in a section: its name on the left, its value on the right
/// in secondary text, wrapping under the name when it does not fit.
pub(crate) fn detail_row(
    label: &'static str,
    value: impl Into<SharedString>,
    cx: &App,
) -> AnyElement {
    let metrics = UiMetrics::read(cx);

    h_flex()
        .w_full()
        .flex_wrap()
        .justify_between()
        .gap_x(metrics.spacing(12.))
        .py(metrics.spacing(8.))
        .text_sm()
        .line_height(relative(1.3))
        .child(div().flex_shrink_0().child(label))
        .child(
            div()
                .min_w_0()
                .text_right()
                .text_color(cx.theme().muted_foreground)
                .child(value.into()),
        )
        .into_any_element()
}

/// A segmented choice for a settings row.
pub(crate) fn segmented(
    id: &'static str,
    options: impl IntoIterator<Item = Button>,
    metrics: UiMetrics,
) -> AnyElement {
    ButtonGroup::new(id)
        .max_w_full()
        .flex_wrap()
        .outline()
        .with_size(metrics.control_size())
        .children(options)
        .into_any_element()
}

/// Whether the field behind `handle` was focused from the keyboard, with Tab,
/// rather than by a click. Text fields show their focus ring only then: once a
/// field has focus, typing in it does not change the answer. `id` keys the
/// remembered state, so it must be stable for the field.
pub(crate) fn keyboard_focused(
    id: impl Into<ElementId>,
    handle: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let state = window.use_keyed_state(id.into(), cx, |_, _| KeyboardFocus::default());
    let focused = handle.is_focused(window);
    let by_keyboard = window.last_input_was_keyboard();

    state.update(cx, |state, _| {
        if focused && !state.focused {
            state.by_keyboard = by_keyboard;
        }
        state.focused = focused;

        focused && state.by_keyboard
    })
}

#[derive(Default)]
struct KeyboardFocus {
    focused: bool,
    by_keyboard: bool,
}

/// Frames a borderless Kit `Textarea` with the input border and radius, in the
/// focus color while `ring` (see [`keyboard_focused`]). Kit draws every focused
/// text field with a ring-colored border and an outer ring; `Input` can turn that
/// off (`focus_bordered`), `Textarea` cannot, so a textarea draws no border of
/// its own and this frame owns it.
pub(crate) fn framed_field(field: impl IntoElement, ring: bool, cx: &App) -> AnyElement {
    div()
        .w_full()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(if ring {
            cx.theme().ring
        } else {
            cx.theme().input
        })
        .overflow_hidden()
        .child(field)
        .into_any_element()
}

pub(crate) fn caption(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .text_xs()
        .line_height(gpui_kit::relative(1.4))
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}

/// `text` as a sentence: a capital first letter and a final period, for engine
/// and system errors shown beside Halfstep's own messages.
pub(crate) fn sentence(text: &str) -> String {
    let mut chars = text.trim_end().chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut sentence: String = first.to_uppercase().chain(chars).collect();

    if !sentence.ends_with(['.', '?', '!', '…']) {
        sentence.push('.');
    }

    sentence
}

#[cfg(test)]
mod tests {
    use super::{size_counter_label, text_label};
    use gpui_kit::Keystroke;

    #[test]
    fn the_size_counter_reads_in_kilobytes_to_one_decimal() {
        assert_eq!(size_counter_label(0, 32 * 1024), "0.0 / 32 KB");
        assert_eq!(size_counter_label(1229, 32 * 1024), "1.2 / 32 KB");
        assert_eq!(size_counter_label(33 * 1024, 32 * 1024), "33.0 / 32 KB");
    }

    /// gpui 0.3.10 allowed a break before "?", leaving it alone on the next line;
    /// 0.3.11 wraps by Unicode line-break rules (UAX #14).
    #[gpui::test]
    fn a_question_mark_never_starts_a_wrapped_line(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{IndentAdjustment, LineFragment, font, px};

        let text = "Can you read what is on my screenshot?";
        let mut wrapper = cx.update(|cx| {
            cx.text_system()
                .line_wrapper(font(".SystemUIFont"), px(14.))
        });
        let fragments = [LineFragment::text(text)];

        // From the width of "screenshot?" up: narrower lines must split words anyway.
        for width in (100..320).step_by(2) {
            for boundary in
                wrapper.wrap_line(&fragments, px(width as f32), IndentAdjustment::NoIndent)
            {
                assert_ne!(
                    text[boundary.ix..].chars().next(),
                    Some('?'),
                    "at {width} pt a line starts with the question mark"
                );
            }
        }
    }

    #[test]
    fn text_labels_spell_modifiers_in_macos_order() {
        let label = |source| text_label(&Keystroke::parse(source).expect("keystroke"));

        assert_eq!(label("cmd-shift-enter"), "Shift Cmd Enter");
        assert_eq!(label("ctrl-alt-cmd-k"), "Ctrl Option Cmd K");
        assert_eq!(label("shift-enter"), "Shift Enter");
        assert_eq!(label("escape"), "Esc");
        assert_eq!(label("cmd-,"), "Cmd ,");
    }

    #[test]
    fn native_errors_read_as_captions() {
        assert_eq!(
            super::sentence("this shortcut is already used by Halfstep's other global shortcut"),
            "This shortcut is already used by Halfstep's other global shortcut."
        );
        assert_eq!(
            super::sentence("Already a sentence."),
            "Already a sentence."
        );
        assert_eq!(super::sentence("is it reachable?\n"), "Is it reachable?");
        assert_eq!(super::sentence(""), "");
    }
}
