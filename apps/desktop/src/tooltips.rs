//! Hover tooltips with macOS-style warm-up.
//!
//! Each window has one layer built on Base's overlay, which owns the show delay
//! and placement. A cold tooltip fades in while easing out of its trigger, and
//! fades back toward it when it hides. Switching between triggers swaps the
//! tooltip in place without motion; the library's slide from the previous
//! trigger jumps when both tooltips are clamped to the panel edge. After a
//! tooltip hides, its neighbors on the same row stay warm for [`WARM_WINDOW`]
//! and show without delay or animation. A trigger elsewhere, such as another
//! toolbar, starts cold.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::base::animation::cubic_bezier;
use gpui_kit::base::{
    TooltipDefaults, TooltipOverlay, TooltipPositioner, TooltipRequest, TooltipTransition,
};
use gpui_kit::component::{ActiveTheme, tooltip::Tooltip};
use gpui_kit::{
    Animation, AnimationExt, AnyElement, AnyView, App, AppContext, Bounds, Context, Div, ElementId,
    Entity, EntityId, Global, Pixels, Render, RenderOnce, SharedString, Stateful, StyleRefinement,
    Subscription, Task, Window, WindowId, canvas, deferred, div, prelude::*, px, rems,
};

/// How long after a tooltip hides that a neighbor still shows without delay.
const WARM_WINDOW: Duration = Duration::from_millis(1000);

/// A cold tooltip's entrance, within the 125–200 ms range for small popovers.
const ENTER_DURATION: Duration = Duration::from_millis(150);

/// Exits are shorter than entrances, so dismissal never feels like it lags.
const EXIT_DURATION: Duration = Duration::from_millis(100);

/// How far an entering tooltip travels out of its trigger; exits travel half
/// of it back. Reduce Motion keeps only the fade.
const TRAVEL: Pixels = px(4.);

/// Room a one-line tooltip needs above its trigger, margins included. Base
/// places a tooltip above its trigger when this fits and below otherwise.
const ABOVE_CLEARANCE: Pixels = px(48.);

/// A comfortable line length for tooltip text, in rems so it follows the text size.
const MAX_TEXT_REMS: f32 = 20.;

/// Horizontal space around a tooltip's text on each side: Base's window margin,
/// the popup margin, its border and its padding.
const TEXT_INSET: Pixels = px(4. + 12. + 1. + 8.);

/// Paint order of Base's tooltip overlay, so an exiting copy stays on top too.
const TOOLTIP_PRIORITY: usize = 200;

type HoverListener = Box<dyn Fn(&bool, &mut Window, &mut App)>;

/// Wraps `child` so hovering it shows `text` through the window's tooltip layer.
/// Text after a line break shows as a second, dimmed line.
pub(crate) fn tooltip(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    child: impl IntoElement,
) -> TooltipTrigger {
    let id = id.into();

    TooltipTrigger {
        base: div().id(id.clone()).relative(),
        id,
        text: text.into(),
        on_hover: None,
        child: child.into_any_element(),
    }
}

/// The window's tooltip overlay. Every root view that hosts triggers renders it.
///
/// It positions itself in window coordinates and takes no layout space.
pub(crate) fn overlay(window: &mut Window, cx: &mut App) -> AnyElement {
    TooltipLayer::for_window(window, cx).into_any_element()
}

/// A hover target that shows a text tooltip, created by [`tooltip`].
#[derive(IntoElement)]
pub(crate) struct TooltipTrigger {
    base: Stateful<Div>,
    id: ElementId,
    text: SharedString,
    on_hover: Option<HoverListener>,
    child: AnyElement,
}

impl TooltipTrigger {
    /// Also reports hover changes; an element supports only one hover listener.
    pub(crate) fn on_hover(
        mut self,
        listener: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_hover = Some(Box::new(listener));
        self
    }
}

/// Styles the wrapper, for example so a truncating child can still shrink.
impl Styled for TooltipTrigger {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

/// Lives in the trigger's element state, so it is released once a frame no
/// longer renders the trigger.
#[derive(Default)]
struct TriggerToken {
    bounds: Bounds<Pixels>,
}

impl RenderOnce for TooltipTrigger {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let token = window.use_keyed_state((self.id.clone(), "tooltip-trigger"), cx, |_, _| {
            TriggerToken::default()
        });
        let bounds_token = token.clone();
        let press_token = token.clone();
        let text = self.text;
        let on_hover = self.on_hover;

        self.base
            .child(self.child)
            .child(
                canvas(
                    move |bounds, _, cx| {
                        bounds_token.update(cx, |token, _| token.bounds = bounds);
                    },
                    |_, _, _, _| {},
                )
                // Without an inset, an absolute child sits at its static
                // position below the button instead of covering it.
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .on_hover(move |hovered, window, cx| {
                if let Some(on_hover) = &on_hover {
                    on_hover(hovered, window, cx);
                }

                TooltipLayer::hover(&token, &text, *hovered, window, cx);
            })
            // Capture runs before the button, which may stop the event.
            .capture_any_mouse_down(move |_, window, cx| {
                TooltipLayer::press(&press_token, window, cx);
            })
    }
}

#[derive(Default)]
struct TooltipLayers(HashMap<WindowId, Entity<TooltipLayer>>);

impl Global for TooltipLayers {}

/// What the overlay's renderer needs from the layer, and what it reports back.
#[derive(Default)]
struct Drawn {
    /// The tooltip last drawn; `None` until the current one is on screen.
    view: Option<AnyView>,
    /// Whether the next entrance animates; warm tooltips appear at once.
    animates_enter: bool,
    /// Where an entrance starts, offset toward the trigger.
    enter_offset: Pixels,
}

/// A hidden tooltip's copy, fading back toward its trigger.
struct Exit {
    view: AnyView,
    trigger: Bounds<Pixels>,
    offset: Pixels,
    epoch: usize,
}

/// One window's tooltip state: which trigger owns the overlay, how warm it is,
/// and the copy of a tooltip that is fading out.
struct TooltipLayer {
    overlay: Entity<TooltipOverlay>,
    /// The hovered trigger, which alone may hide the tooltip on leave.
    owner: Option<EntityId>,
    owner_released: Option<Subscription>,
    /// A pressed trigger keeps its tooltip dismissed until the pointer leaves.
    pressed: Option<EntityId>,
    drawn: Rc<RefCell<Drawn>>,
    /// The current request's trigger, where an exiting copy is placed.
    trigger: Bounds<Pixels>,
    warm_until: Option<Instant>,
    hide_task: Option<Task<()>>,
    exit: Option<Exit>,
    exit_task: Option<Task<()>>,
    exit_epoch: usize,
}

impl TooltipLayer {
    fn for_window(window: &mut Window, cx: &mut App) -> Entity<Self> {
        let window_id = window.window_handle().window_id();
        if let Some(layer) = cx
            .try_global::<TooltipLayers>()
            .and_then(|layers| layers.0.get(&window_id))
        {
            return layer.clone();
        }

        let drawn = Rc::new(RefCell::new(Drawn::default()));
        let layer = cx.new(|cx| Self {
            overlay: cx.new(|_| TooltipOverlay::new().render_with(render_tooltip(drawn.clone()))),
            owner: None,
            owner_released: None,
            pressed: None,
            drawn,
            trigger: Bounds::default(),
            warm_until: None,
            hide_task: None,
            exit: None,
            exit_task: None,
            exit_epoch: 0,
        });
        cx.default_global::<TooltipLayers>()
            .0
            .insert(window_id, layer.clone());

        layer
    }

    fn hover(
        token: &Entity<TriggerToken>,
        text: &SharedString,
        hovered: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layer = Self::for_window(window, cx);
        layer.update(cx, |layer, cx| {
            if hovered {
                layer.show(token, text.clone(), window, cx);
            } else {
                layer.leave(token.entity_id(), cx);
            }
        });
    }

    fn press(token: &Entity<TriggerToken>, window: &mut Window, cx: &mut App) {
        let layer = Self::for_window(window, cx);
        layer.update(cx, |layer, cx| {
            layer.pressed = Some(token.entity_id());
            layer.dismiss(cx);
        });
    }

    fn show(
        &mut self,
        token: &Entity<TriggerToken>,
        text: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trigger = token.entity_id();
        if self.pressed == Some(trigger) {
            return;
        }

        // Only a neighbor of the last trigger shares its tooltip; anything else
        // fades the old one out and starts cold, with the delay and entrance.
        let bounds = token.read(cx).bounds;
        // Hover listeners run in reverse paint order, so when the pointer jumps
        // straight onto a neighbor its enter arrives before the old leave.
        let visible = self.drawn.borrow().view.is_some();
        let recent = self
            .warm_until
            .is_some_and(|until| cx.background_executor().now() < until);
        let warm = are_neighbors(self.trigger, bounds) && (visible || recent);
        self.hide_task = None;
        if warm {
            self.end_exit(cx);
        } else {
            self.begin_exit(cx);
        }
        self.trigger = bounds;
        {
            let mut drawn = self.drawn.borrow_mut();
            if !warm {
                drawn.view = None;
            }
            drawn.animates_enter = !warm;
            drawn.enter_offset = enter_offset(self.trigger);
        }

        // A trigger can disappear without a hover-leave, for example when its
        // click swaps the screen. Its token is released with the next frame.
        self.owner = Some(trigger);
        self.owner_released = Some(cx.observe_release(token, move |layer, _, cx| {
            if layer.owner == Some(trigger) {
                layer.owner = None;
                layer.dismiss(cx);
            }
        }));

        let request =
            TooltipRequest::new(self.trigger, move |window, cx| {
                let text = text.clone();
                Tooltip::element(move |window, cx| {
                    let selector = format!("tooltip {text}");
                    // Lines after the first are a quieter detail, such as a cost.
                    let (lead, detail) = match text.split_once('\n') {
                        Some((lead, detail)) => (lead.to_owned(), Some(detail.to_owned())),
                        None => (text.to_string(), None),
                    };

                    div()
                        .debug_selector(move || selector.clone())
                        .max_w(max_text_width(window))
                        .child(lead)
                        .children(detail.map(|detail| {
                            div().text_color(cx.theme().muted_foreground).child(detail)
                        }))
                })
                .build(window, cx)
            });
        let request = if warm {
            request.with_show_delay(Duration::ZERO)
        } else {
            request
        };
        self.overlay
            .update(cx, |overlay, cx| overlay.request_show(request, window, cx));
    }

    fn leave(&mut self, trigger: EntityId, cx: &mut Context<Self>) {
        if self.pressed == Some(trigger) {
            self.pressed = None;
        }
        // Hover listeners run in reverse paint order, so the next trigger may
        // already own the tooltip.
        if self.owner != Some(trigger) {
            return;
        }

        self.owner = None;
        self.owner_released = None;
        if self.drawn.borrow().view.is_none() {
            // The cold delay has not elapsed, so there is nothing to fade.
            self.overlay.update(cx, |overlay, cx| overlay.hide(cx));
            return;
        }

        // The tooltip lingers through the grace period, so moving to a
        // neighbor swaps it instead of hiding and showing it again.
        let grace_period = TooltipDefaults::global(cx).grace_period();
        self.stay_warm(grace_period, cx);
        self.hide_task = Some(cx.spawn(async move |layer, cx| {
            cx.background_executor().timer(grace_period).await;
            layer.update(cx, |layer, cx| layer.begin_exit(cx)).ok();
        }));
    }

    /// Hides the tooltip at once, as a press or a removed trigger requires.
    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.stay_warm(Duration::ZERO, cx);
        self.hide_task = None;
        self.end_exit(cx);
        self.drawn.borrow_mut().view = None;
        self.overlay.update(cx, |overlay, cx| overlay.hide(cx));
    }

    /// Replaces the visible tooltip with a copy that fades back toward its trigger.
    fn begin_exit(&mut self, cx: &mut Context<Self>) {
        self.hide_task = None;
        self.overlay.update(cx, |overlay, cx| overlay.hide(cx));
        let (view, offset) = {
            let mut drawn = self.drawn.borrow_mut();
            (drawn.view.take(), drawn.enter_offset / 2.)
        };
        let Some(view) = view else {
            return;
        };

        self.exit_epoch += 1;
        self.exit = Some(Exit {
            view,
            trigger: self.trigger,
            offset,
            epoch: self.exit_epoch,
        });
        self.exit_task = Some(cx.spawn(async move |layer, cx| {
            cx.background_executor().timer(EXIT_DURATION).await;
            layer.update(cx, |layer, cx| layer.end_exit(cx)).ok();
        }));
        cx.notify();
    }

    fn end_exit(&mut self, cx: &mut Context<Self>) {
        self.exit_task = None;
        if self.exit.take().is_some() {
            cx.notify();
        }
    }

    /// Keeps later triggers warm if a tooltip was drawn, counting from when it
    /// hides, `visible_for` from now.
    fn stay_warm(&mut self, visible_for: Duration, cx: &App) {
        if self.drawn.borrow().view.is_some() {
            self.warm_until = Some(cx.background_executor().now() + visible_for + WARM_WINDOW);
        }
    }
}

impl Render for TooltipLayer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reduce_motion = cx.reduce_motion();

        div()
            .absolute()
            .child(self.overlay.clone())
            .children(self.exit.as_ref().map(|exit| exit.render(reduce_motion)))
    }
}

impl Exit {
    fn render(&self, reduce_motion: bool) -> AnyElement {
        let offset = if reduce_motion { px(0.) } else { self.offset };
        let tooltip = div().child(self.view.clone()).with_animation(
            ElementId::from(("tooltip-exit", self.epoch)),
            Animation::new(EXIT_DURATION).with_easing(ease_out()),
            move |element, delta| element.opacity(1. - delta).top(offset * delta),
        );

        deferred(TooltipPositioner::new(self.trigger).child(tooltip))
            .with_priority(TOOLTIP_PRIORITY)
            .into_any_element()
    }
}

/// Whether two triggers sit side by side on one row, like a toolbar's buttons,
/// and so share one tooltip. A trigger is its own neighbor.
fn are_neighbors(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    let same_row = a.top() < b.bottom() && b.top() < a.bottom();
    let gap = (a.left() - b.right()).max(b.left() - a.right());

    same_row && gap <= a.size.height.min(b.size.height)
}

/// Wraps long tooltip text so the popup fits inside the window; Base then
/// clamps it between the window edges instead of letting it overflow.
fn max_text_width(window: &Window) -> Pixels {
    let comfortable = rems(MAX_TEXT_REMS).to_pixels(window.rem_size());
    let available = window.viewport_size().width - TEXT_INSET * 2.;

    comfortable.min(available).max(px(0.))
}

/// Where an entering tooltip starts, offset toward the side of its trigger.
fn enter_offset(trigger: Bounds<Pixels>) -> Pixels {
    if trigger.top() >= ABOVE_CLEARANCE {
        TRAVEL
    } else {
        -TRAVEL
    }
}

/// A strong ease-out: responsive at the start, settled at the end.
fn ease_out() -> impl Fn(f32) -> f32 {
    cubic_bezier(0.23, 1., 0.32, 1.)
}

/// Eases a cold tooltip out of its trigger and swaps warm ones in place,
/// instead of sliding from the previous trigger.
fn render_tooltip(
    drawn: Rc<RefCell<Drawn>>,
) -> impl Fn(AnyView, TooltipTransition, &mut Window, &mut App) -> AnyElement + 'static {
    move |view, transition, _, cx| {
        let (animates_enter, enter_offset) = {
            let mut drawn = drawn.borrow_mut();
            drawn.view = Some(view.clone());
            (drawn.animates_enter, drawn.enter_offset)
        };
        let offset = if cx.reduce_motion() {
            px(0.)
        } else {
            enter_offset
        };
        let element = div().child(view);

        match transition {
            TooltipTransition::Enter { epoch } if animates_enter => element
                .with_animation(
                    ElementId::from(("tooltip-enter", epoch)),
                    Animation::new(ENTER_DURATION).with_easing(ease_out()),
                    move |element, delta| element.opacity(delta).top(offset * (1. - delta)),
                )
                .into_any_element(),
            TooltipTransition::Enter { .. } | TooltipTransition::Switch { .. } => {
                element.into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        ABOVE_CLEARANCE, EXIT_DURATION, TRAVEL, WARM_WINDOW, are_neighbors, enter_offset, tooltip,
    };
    use crate::{appearance::UiMetrics, icon_button, panel_header};
    use gpui_kit::component::{h_flex, v_flex};
    use gpui_kit::{
        AppContext, Bounds, Context, Entity, Pixels, Point, Render, TestAppContext,
        VisualTestContext, Window, WindowBounds, WindowOptions, assets, div, point, prelude::*, px,
        size,
    };

    const LONG_TEXT: &str = "1,234 of 1,000,000 tokens used in this conversation, \
        including the system prompt, attached screenshots and every earlier exchange";

    struct Harness {
        shows_back: bool,
    }

    impl Render for Harness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .size_full()
                .child(panel_header(
                    None,
                    [
                        icon_button("settings", assets::IconName::Settings2, "Settings")
                            .into_any_element(),
                        icon_button("collapse", assets::IconName::Minus, "Collapse")
                            .into_any_element(),
                    ],
                    cx,
                ))
                .when(self.shows_back, |this| {
                    this.child(tooltip(
                        "back",
                        "Back",
                        div().debug_selector(|| "back".to_owned()).size(px(40.)),
                    ))
                })
                .child(h_flex().justify_end().child(tooltip(
                    "edge",
                    LONG_TEXT,
                    div().debug_selector(|| "edge".to_owned()).size(px(16.)),
                )))
                .child(super::overlay(window, cx))
        }
    }

    fn open(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Harness>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
            cx.set_reduce_motion(true);
        });
        let (window, harness) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(440.), px(460.)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| cx.new(|_| Harness { shows_back: true }),
            )
            .expect("open tooltip fixture")
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        draw(&mut cx);

        (cx, harness)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn wait(cx: &mut VisualTestContext, duration: Duration) {
        cx.executor().advance_clock(duration);
        cx.run_until_parked();
        draw(cx);
    }

    fn hover(cx: &mut VisualTestContext, at: Point<Pixels>) {
        cx.simulate_mouse_move(at, None, Default::default());
        draw(cx);
    }

    fn tooltip_bounds(cx: &mut VisualTestContext, text: &str) -> Option<Bounds<Pixels>> {
        // `debug_bounds` wants a static selector; leaking a few test strings is fine.
        let selector: &'static str = Box::leak(format!("tooltip {text}").into_boxed_str());

        cx.debug_bounds(selector)
    }

    fn assert_shown(cx: &mut VisualTestContext, text: &str, when: &str) {
        assert!(
            tooltip_bounds(cx, text).is_some(),
            "{text:?} tooltip should show {when}"
        );
    }

    fn assert_hidden(cx: &mut VisualTestContext, text: &str, when: &str) {
        assert!(
            tooltip_bounds(cx, text).is_none(),
            "{text:?} tooltip should be hidden {when}"
        );
    }

    /// The header buttons sit at the right end of their slots.
    fn header_button(cx: &mut VisualTestContext, slot: &'static str) -> Point<Pixels> {
        let slot = cx.debug_bounds(slot).expect("header slot laid out");

        point(slot.right() - px(12.), slot.center().y)
    }

    fn away() -> Point<Pixels> {
        point(px(200.), px(400.))
    }

    #[gpui::test]
    fn switching_to_a_neighbor_is_immediate_and_in_place(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");
        let collapse = header_button(&mut cx, "panel-header-collapse");

        hover(&mut cx, settings);
        assert_hidden(&mut cx, "Settings", "before the cold delay");
        wait(&mut cx, Duration::from_millis(600));
        let shown = tooltip_bounds(&mut cx, "Settings").expect("cold tooltip after the delay");

        hover(&mut cx, point(settings.x + px(14.), settings.y));
        wait(&mut cx, Duration::from_millis(40));
        hover(&mut cx, collapse);
        let switched = tooltip_bounds(&mut cx, "Collapse").expect("warm tooltip at once");
        assert_hidden(&mut cx, "Settings", "after switching to Collapse");

        // Both tooltips are clamped to the panel edge, so neither moves.
        wait(&mut cx, Duration::from_millis(250));

        let settled = tooltip_bounds(&mut cx, "Collapse");
        assert_eq!(settled, Some(switched), "switched tooltip must not slide");
        // Text widths round differently, so allow a pixel between the two.
        let edge_drift = (switched.right() - shown.right()).abs();
        assert!(
            edge_drift <= px(1.),
            "clamped tooltips share the panel edge, drift {edge_drift:?}"
        );
    }

    #[gpui::test]
    fn tooltip_sits_just_below_its_button(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");
        // Small icon buttons are 24 px tall and centered in their slot.
        let button_bottom = settings.y + px(12.);

        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(600));

        let shown = tooltip_bounds(&mut cx, "Settings").expect("cold tooltip after the delay");
        let gap = shown.top() - button_bottom;
        assert!(
            px(0.) < gap && gap < px(20.),
            "tooltip text should start just below the button, gap {gap:?}"
        );
    }

    #[gpui::test]
    fn jumping_straight_onto_a_neighbor_swaps_at_once(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");
        let collapse = header_button(&mut cx, "panel-header-collapse");
        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(600));

        // One pointer move lands on the neighbor without crossing the gap.
        hover(&mut cx, collapse);

        assert_shown(&mut cx, "Collapse", "at once");
        assert_hidden(&mut cx, "Settings", "after the swap");
    }

    #[gpui::test]
    fn stays_warm_after_hiding_then_cools_down(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");
        let collapse = header_button(&mut cx, "panel-header-collapse");

        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(600));
        hover(&mut cx, away());
        wait(&mut cx, Duration::from_millis(500));
        assert_hidden(&mut cx, "Settings", "after the grace period and exit");

        hover(&mut cx, collapse);
        assert_shown(&mut cx, "Collapse", "at once while warm");

        hover(&mut cx, away());
        wait(&mut cx, WARM_WINDOW + Duration::from_millis(400));
        hover(&mut cx, settings);
        assert_hidden(&mut cx, "Settings", "at once after cooling down");

        wait(&mut cx, Duration::from_millis(600));
        assert_shown(&mut cx, "Settings", "after the cold delay");
    }

    #[gpui::test]
    fn hiding_fades_a_copy_in_place_then_removes_it(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");
        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(600));
        let shown = tooltip_bounds(&mut cx, "Settings").expect("cold tooltip after the delay");

        hover(&mut cx, away());
        wait(&mut cx, Duration::from_millis(310));
        // Reduce Motion is on here, so the fading copy does not travel.
        let exiting = tooltip_bounds(&mut cx, "Settings");
        assert_eq!(
            exiting,
            Some(shown),
            "exit fades in place after the grace period"
        );

        wait(&mut cx, EXIT_DURATION);
        assert_hidden(&mut cx, "Settings", "once the exit finishes");
    }

    #[gpui::test]
    fn leaving_before_the_delay_shows_nothing(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");

        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(300));
        hover(&mut cx, away());
        wait(&mut cx, Duration::from_millis(600));

        assert_hidden(
            &mut cx,
            "Settings",
            "when the pointer left during the delay",
        );
    }

    #[gpui::test]
    fn another_group_starts_cold_while_the_old_tooltip_fades(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");
        let back = cx.debug_bounds("back").expect("back laid out").center();
        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(600));

        hover(&mut cx, back);
        assert_hidden(&mut cx, "Back", "at once from another group");
        assert_shown(&mut cx, "Settings", "while it fades out");

        wait(&mut cx, EXIT_DURATION + Duration::from_millis(10));
        assert_hidden(&mut cx, "Settings", "after its exit");

        wait(&mut cx, Duration::from_millis(500));
        assert_shown(&mut cx, "Back", "after the cold delay");
    }

    #[gpui::test]
    fn long_text_wraps_and_stays_inside_the_window(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let edge = cx
            .debug_bounds("edge")
            .expect("edge trigger laid out")
            .center();

        hover(&mut cx, edge);
        wait(&mut cx, Duration::from_millis(600));

        let text = tooltip_bounds(&mut cx, LONG_TEXT).expect("long tooltip shown");
        assert!(
            text.left() >= px(0.),
            "left edge inside the window: {text:?}"
        );
        assert!(
            text.right() <= px(440.),
            "right edge inside the window: {text:?}"
        );
        assert!(text.size.height > px(20.), "long text wraps: {text:?}");
    }

    #[test]
    fn neighbors_share_a_row_and_sit_close_together() {
        let button = |x: f32, y: f32| Bounds::new(point(px(x), px(y)), size(px(24.), px(24.)));
        let settings = button(374., 14.);

        assert!(
            are_neighbors(settings, settings),
            "a trigger is its own neighbor"
        );
        assert!(
            are_neighbors(settings, button(402., 14.)),
            "adjacent header buttons"
        );
        assert!(
            are_neighbors(button(402., 14.), settings),
            "in either direction"
        );
        assert!(
            !are_neighbors(settings, button(374., 60.)),
            "the toolbar row below"
        );
        assert!(
            !are_neighbors(settings, button(300., 14.)),
            "a distant button in the row"
        );
    }

    #[test]
    fn entrances_start_toward_the_trigger_side() {
        let near_top = Bounds::new(point(px(0.), px(14.)), size(px(24.), px(24.)));
        let lower = Bounds::new(point(px(0.), ABOVE_CLEARANCE), size(px(24.), px(24.)));

        assert_eq!(
            enter_offset(near_top),
            -TRAVEL,
            "tooltip below starts higher"
        );
        assert_eq!(enter_offset(lower), TRAVEL, "tooltip above starts lower");
    }

    #[gpui::test]
    fn pressing_dismisses_until_the_pointer_leaves(cx: &mut TestAppContext) {
        let (mut cx, _) = open(cx);
        let settings = header_button(&mut cx, "panel-header-primary");

        hover(&mut cx, settings);
        wait(&mut cx, Duration::from_millis(600));

        cx.simulate_click(settings, Default::default());
        draw(&mut cx);
        assert_hidden(&mut cx, "Settings", "after a press");

        hover(&mut cx, point(settings.x + px(1.), settings.y));
        wait(&mut cx, Duration::from_millis(600));
        assert_hidden(&mut cx, "Settings", "while the pressed pointer stays");

        hover(&mut cx, away());
        hover(&mut cx, settings);
        assert_shown(&mut cx, "Settings", "on re-entry, still warm");
    }

    #[gpui::test]
    fn removed_trigger_dismisses_its_tooltip(cx: &mut TestAppContext) {
        let (mut cx, harness) = open(cx);
        let back = cx.debug_bounds("back").expect("back laid out").center();

        hover(&mut cx, back);
        wait(&mut cx, Duration::from_millis(600));
        assert_shown(&mut cx, "Back", "after the cold delay");

        cx.update(|_, cx| {
            harness.update(cx, |harness, cx| {
                harness.shows_back = false;
                cx.notify();
            })
        });
        draw(&mut cx);
        wait(&mut cx, Duration::from_millis(50));
        assert_hidden(&mut cx, "Back", "once its trigger is removed");
    }
}
