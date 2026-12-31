use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map::Entry},
    rc::Rc,
    sync::Arc,
};

use gpui_kit::component::{
    ActiveTheme, Disableable, Sizable, WindowExt,
    button::{Button, ButtonGroup},
    dialog::DialogEntrance,
    h_flex,
    notification::Notification,
    v_flex,
};
use gpui_kit::{
    Anchor, App, AppContext, Bounds, Context, Entity, FocusHandle, FontWeight, Image, ImageSource,
    KeyDownEvent, MouseButton, ObjectFit, Path, PathBuilder, Pixels, Point, Render, RenderImage,
    ScrollEvent, SharedString, Size, Window, assets, canvas, div, img, point, prelude::*, px, size,
};

use halfstep_macos::PdfPageImage;

use crate::{appearance::UiMetrics, tooltips::tooltip, ui_kit};

const MAX_ZOOM: f32 = 8.;
const ZOOM_STEP: f32 = 1.25;
/// Dialog padding around the header and image, in comfortable points.
const DIALOG_PADDING: f32 = 12.;
/// Narrowest image area, so the header row fits beside a small image.
const MIN_VIEWPORT_WIDTH: f32 = 320.;
/// Shortest image area, so a very wide strip stays easy to scroll and zoom.
const MIN_VIEWPORT_HEIGHT: f32 = 64.;
/// First-frame guess at the header row height, replaced by the measured one.
const ESTIMATED_HEADER_HEIGHT: f32 = 32.;
/// Gap between the header row and the image, in comfortable points.
const HEADER_GAP: f32 = 8.;
/// The dialog surface's border width (`border_1`), inside its set width.
const DIALOG_BORDER: f32 = 1.;
/// Pixels on the long edge of a previewed PDF page: sharp at fit on a Retina window,
/// and readable when zoomed.
const PDF_PAGE_EDGE: usize = 2000;
/// Drawn pages kept on each side of the one shown. A page is about 16 MB of pixels,
/// so the rest are dropped and drawn again if the reader comes back.
const KEPT_PAGES: usize = 2;

/// Keys the notice that a PDF page could not be shown, so a retry replaces it
/// instead of stacking.
struct PdfPageFailed;

/// Previews an attached image under `title`, its name. The decoded image leaves
/// GPUI's asset cache and sprite atlas when the preview closes.
pub(crate) fn show(
    title: SharedString,
    image: Arc<Image>,
    image_size: Size<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let viewer = open(title, image.clone().into(), image_size, window, cx);
    cx.observe_release_in(&viewer, window, move |_, window, cx| {
        if let Some(decoded) = image.clone().get_render_image(window, cx) {
            let _ = window.drop_image(decoded);
        }
        image.remove_asset(cx);
    })
    .detach();
}

/// An image drawn from `bgra` pixels, four bytes each in blue, green, red, alpha
/// order. It bypasses the asset cache, so its owner removes it with [`release`].
pub(crate) fn bgra_image(bgra: Vec<u8>, width: usize, height: usize) -> Option<Arc<RenderImage>> {
    let buffer = image::RgbaImage::from_raw(
        u32::try_from(width).ok()?,
        u32::try_from(height).ok()?,
        bgra,
    )?;

    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Removes images drawn from memory from every window's sprite atlas once the
/// current update ends, when every window can be reached.
pub(crate) fn release(images: Vec<Arc<RenderImage>>, cx: &mut App) {
    if images.is_empty() {
        return;
    }

    cx.defer(move |cx| {
        for image in images {
            cx.drop_image(image, None);
        }
    });
}

/// Previews an image drawn in memory, such as a diagram. The preview owns it
/// and removes it from the sprite atlas when it closes.
pub(crate) fn show_rendered(
    title: SharedString,
    image: Arc<RenderImage>,
    window: &mut Window,
    cx: &mut App,
) {
    let pixels = image.size(0);
    let image_size = size(px(pixels.width.0 as f32), px(pixels.height.0 as f32));
    let viewer = open(title, image.clone().into(), image_size, window, cx);
    cx.observe_release_in(&viewer, window, move |_, window, _| {
        let _ = window.drop_image(image);
    })
    .detach();
}

/// Previews a PDF in the app, a page at a time. Pages are drawn on the Mac as they are
/// shown, so the PDF never leaves memory and the dialog follows the window's
/// screen-sharing setting. Its first page is drawn before the dialog opens; when that
/// fails and no dialog is open, a notice says so instead.
pub(crate) fn show_pdf(
    title: SharedString,
    data: Arc<Vec<u8>>,
    pages: usize,
    window: &mut Window,
    cx: &mut App,
) {
    window.remove_notification::<PdfPageFailed>(cx);
    let drawing = cx.background_spawn({
        let data = data.clone();
        async move { halfstep_macos::pdf_page_image(&data, 1, PDF_PAGE_EDGE, true) }
    });
    window
        .spawn(cx, async move |cx| {
            let first = drawing.await.and_then(page_source);
            let _ = cx.update(|window, cx| {
                let Some((image, image_size)) = first else {
                    if !window.has_active_dialog(cx) {
                        window.push_notification(
                            Notification::error("Try opening the attachment again.")
                                .title("Couldn't open PDF")
                                .id::<PdfPageFailed>(),
                            cx,
                        );
                    }

                    return;
                };
                let viewer = open(title, image.clone().into(), image_size, window, cx);
                cx.observe_release_in(&viewer, window, |viewer, window, _| {
                    let drawn = viewer.pdf.as_ref().map(|pdf| pdf.drawn.values());
                    for (page, _) in drawn.into_iter().flatten() {
                        let _ = window.drop_image(page.clone());
                    }
                })
                .detach();
                viewer.update(cx, |viewer, _| {
                    viewer.viewport = ImageViewport::page(image_size);
                    viewer.pdf = Some(PdfPages {
                        data,
                        count: pages.max(1),
                        shown: 1,
                        requested: 1,
                        frame: image_size,
                        drawn: HashMap::from([(1, (image, image_size))]),
                        in_flight: HashSet::new(),
                    });
                });
            });
        })
        .detach();
}

/// A drawn page as an image and its size in image pixels.
fn page_source(page: PdfPageImage) -> Option<(Arc<RenderImage>, Size<Pixels>)> {
    let image_size = size(px(page.width as f32), px(page.height as f32));

    Some((bgra_image(page.bgra, page.width, page.height)?, image_size))
}

/// A previewed PDF: its bytes, and the pages drawn so far.
struct PdfPages {
    data: Arc<Vec<u8>>,
    count: usize,
    /// The page on screen, counted from 1, which the header names.
    shown: usize,
    /// The page last navigated to; ahead of `shown` while it is drawn.
    requested: usize,
    /// The first page's size, which sizes the frame for every page: trimmed pages
    /// differ, and a frame that followed them would jump while paging.
    frame: Size<Pixels>,
    /// Pages near the one shown, by number; see [`KEPT_PAGES`].
    drawn: HashMap<usize, (Arc<RenderImage>, Size<Pixels>)>,
    /// Pages currently rendering in the background, preventing duplicate work when
    /// stepping back and forth rapidly.
    in_flight: HashSet<usize>,
}

fn open(
    title: SharedString,
    image: ImageSource,
    image_size: Size<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ImagePreview> {
    window.remove_notification::<PdfPageFailed>(cx);

    // Key, not active: activating Halfstep would take the menu bar from the app
    // in front. Trackpad pinch only reaches the active app, so the preview zooms
    // with Command-scroll, + and - and its buttons instead.
    window.activate_window();
    let viewer = cx.new(|cx| ImagePreview::new(title, image, image_size, cx));
    let focus = viewer.read(cx).focus.clone();
    let dialog_viewer = viewer.clone();
    window.open_dialog(cx, move |dialog, window, cx| {
        let layout = dialog_viewer.read(cx).layout(window, cx);

        dialog
            .centered()
            .entrance(DialogEntrance::Fade)
            .close_button(false)
            .p(layout.padding)
            .width(layout.dialog_width)
            .on_close({
                let viewer = dialog_viewer.clone();
                move |_, window, cx| {
                    viewer.update(cx, |viewer, cx| viewer.abandon_page(window, cx));
                }
            })
            .child(dialog_viewer.clone())
    });
    focus.focus(window, cx);

    viewer
}

/// Dialog and image sizes derived from the window, so the dark area hugs the
/// image instead of letterboxing it in a fixed-height box.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PreviewLayout {
    padding: Pixels,
    dialog_width: Pixels,
    viewport: Size<Pixels>,
}

#[derive(Clone, Copy, Debug)]
struct ImageViewport {
    image_size: Size<Pixels>,
    bounds: Bounds<Pixels>,
    /// A multiple of fit, keeping the lower limit useful at every window size.
    zoom: f32,
    pan: Point<Pixels>,
    /// Fit means the full width, scrolling down a tall image, as a document page reads.
    fit_width: bool,
    /// Waiting for the first bounds to start at the image's top edge.
    start_at_top: bool,
}

impl ImageViewport {
    fn new(image_size: Size<Pixels>) -> Self {
        Self {
            image_size,
            bounds: Bounds::default(),
            zoom: 1.,
            pan: Point::default(),
            fit_width: false,
            start_at_top: false,
        }
    }

    /// A document page: fitted to the width and shown from its top.
    fn page(image_size: Size<Pixels>) -> Self {
        Self {
            fit_width: true,
            start_at_top: true,
            ..Self::new(image_size)
        }
    }

    fn set_bounds(&mut self, bounds: Bounds<Pixels>) -> bool {
        if self.bounds == bounds {
            return false;
        }

        self.bounds = bounds;
        if self.start_at_top && bounds.size.height > px(0.) {
            self.start_at_top = false;
            self.pan.y = px(f32::MAX);
        }
        self.clamp_pan();

        true
    }

    fn scale(&self) -> f32 {
        let width = self.bounds.size.width / self.image_size.width;
        let fit = if self.fit_width {
            width
        } else {
            width.min(self.bounds.size.height / self.image_size.height)
        };

        fit * self.zoom
    }

    fn image_bounds(&self) -> Bounds<Pixels> {
        let image_size = self.displayed_size();

        Bounds {
            origin: point(
                (self.bounds.size.width - image_size.width) / 2.,
                (self.bounds.size.height - image_size.height) / 2.,
            ) + self.pan,
            size: image_size,
        }
    }

    fn displayed_size(&self) -> Size<Pixels> {
        let scale = self.scale();

        size(
            self.image_size.width * scale,
            self.image_size.height * scale,
        )
    }

    /// Returns whether anything moved, so callers can skip a redraw.
    fn zoom_by(&mut self, factor: f32, anchor: Point<Pixels>) -> bool {
        let previous_scale = self.scale();
        if previous_scale <= 0. || !factor.is_finite() || factor <= 0. {
            return false;
        }

        let before = (self.zoom, self.pan);
        let anchor = anchor - self.bounds.origin;
        let image_point = (anchor - self.image_bounds().origin) / previous_scale;
        self.zoom = (self.zoom * factor).clamp(1., MAX_ZOOM);
        let next_scale = self.scale();
        let next_size = self.displayed_size();
        let centered_origin = point(
            (self.bounds.size.width - next_size.width) / 2.,
            (self.bounds.size.height - next_size.height) / 2.,
        );
        self.pan = anchor - image_point * next_scale - centered_origin;
        self.clamp_pan();

        (self.zoom, self.pan) != before
    }

    /// Returns whether the image moved, so callers can skip a redraw.
    fn pan_by(&mut self, delta: Point<Pixels>) -> bool {
        let before = self.pan;
        self.pan += delta;
        self.clamp_pan();

        self.pan != before
    }

    fn fit(&mut self) {
        self.zoom = 1.;
        self.pan = Point::default();
        if self.fit_width {
            // A page fits from its top, where reading starts.
            self.pan.y = px(f32::MAX);
            self.clamp_pan();
        }
    }

    fn clamp_pan(&mut self) {
        let displayed = self.displayed_size();
        let limit_x = ((displayed.width - self.bounds.size.width) / 2.).max(px(0.));
        let limit_y = ((displayed.height - self.bounds.size.height) / 2.).max(px(0.));
        self.pan.x = self.pan.x.clamp(-limit_x, limit_x);
        self.pan.y = self.pan.y.clamp(-limit_y, limit_y);
    }
}

type CornerCache = Rc<RefCell<Option<(Bounds<Pixels>, Pixels, Vec<Path>)>>>;

struct ImagePreview {
    title: SharedString,
    image: ImageSource,
    viewport: ImageViewport,
    /// Rendered height of everything above the image (header row and gap),
    /// measured after the first frame so large text cannot push the image
    /// out of the dialog.
    header_height: Option<Pixels>,
    focus: FocusHandle,
    /// Set when the preview shows a PDF, which pages instead of showing one image.
    pdf: Option<PdfPages>,
    /// Whether the viewport kept the same bounds for a whole frame. The first frames
    /// measure the header and the viewport, and an image drawn before then could
    /// show square corners while the frame settles.
    settled: bool,
    /// Cached rounded-corner mask paths keyed by `(bounds, radius)` so zoom and pan
    /// paints do not rebuild four Bezier paths on every frame.
    corner_cache: CornerCache,
}

impl ImagePreview {
    fn new(
        title: SharedString,
        image: ImageSource,
        image_size: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            title,
            image,
            viewport: ImageViewport::new(image_size),
            header_height: None,
            focus: cx.focus_handle(),
            pdf: None,
            settled: false,
            corner_cache: Rc::default(),
        }
    }

    /// Shows page `number` of the PDF, drawing it first if it has not been drawn.
    fn go_to_page(&mut self, number: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pdf) = self.pdf.as_mut() else {
            return;
        };
        if number == 0 || number > pdf.count || number == pdf.requested {
            return;
        }

        window.remove_notification::<PdfPageFailed>(cx);
        pdf.requested = number;
        if let Some((image, image_size)) = pdf.drawn.get(&number).cloned() {
            pdf.shown = number;
            self.show_page(image.into(), image_size);
            cx.notify();

            return;
        }

        if !pdf.in_flight.insert(number) {
            cx.notify();

            return;
        }

        let data = pdf.data.clone();
        let drawing = cx.background_spawn(async move {
            halfstep_macos::pdf_page_image(&data, number, PDF_PAGE_EDGE, true)
        });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let page = drawing.await.and_then(page_source);
            let _ = this.update_in(cx, |this, window, cx| {
                this.page_drawn(number, page, window, cx)
            });
        })
        .detach();
    }

    /// Shows page `number` with its number once drawn, unless a later request moved
    /// on. A page that could not be drawn leaves the shown page in place with a notice
    /// at the bottom, clear of the page and close buttons, and asking for it again
    /// retries. A page drawn twice, when the reader came back to it before its first
    /// drawing finished, keeps the first image, which may be on screen already.
    fn page_drawn(
        &mut self,
        number: usize,
        page: Option<(Arc<RenderImage>, Size<Pixels>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pdf) = self.pdf.as_mut() else {
            return;
        };
        pdf.in_flight.remove(&number);
        if let Some(drawn) = page {
            match pdf.drawn.entry(number) {
                Entry::Occupied(_) => release(vec![drawn.0], cx),
                Entry::Vacant(slot) => {
                    slot.insert(drawn);
                }
            }
        }
        let requested = pdf.requested;
        let far = pdf
            .drawn
            .keys()
            .copied()
            .filter(|kept| kept.abs_diff(requested) > KEPT_PAGES && *kept != pdf.shown)
            .collect::<Vec<_>>();
        let dropped = far
            .into_iter()
            .filter_map(|far| pdf.drawn.remove(&far))
            .map(|(image, _)| image)
            .collect();
        release(dropped, cx);
        if requested != number {
            return;
        }

        match pdf.drawn.get(&number).cloned() {
            Some((image, image_size)) => {
                pdf.shown = number;
                self.show_page(image.into(), image_size);
            }
            None => {
                pdf.requested = pdf.shown;
                window.push_notification(
                    Notification::error("Try again or choose another page.")
                        .title(format!("Page {number} not shown"))
                        .placement(Anchor::BottomCenter)
                        .id::<PdfPageFailed>(),
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// Stops waiting for a requested page as the preview closes, and takes its failure
    /// notice along. The preview outlives its closing while it fades out, so a page
    /// failing then would otherwise raise a notice for a preview already gone.
    fn abandon_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pdf) = self.pdf.as_mut() else {
            return;
        };

        pdf.requested = pdf.shown;
        window.remove_notification::<PdfPageFailed>(cx);
    }

    fn show_page(&mut self, image: ImageSource, image_size: Size<Pixels>) {
        let bounds = self.viewport.bounds;
        self.image = image;
        self.viewport = ImageViewport::page(image_size);
        self.viewport.set_bounds(bounds);
    }

    fn step_page(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(requested) = self.pdf.as_ref().map(|pdf| pdf.requested) else {
            return;
        };

        self.go_to_page(requested.saturating_add_signed(step), window, cx);
    }

    fn layout(&self, window: &Window, cx: &App) -> PreviewLayout {
        let metrics = UiMetrics::read(cx);
        let padding = metrics.spacing(DIALOG_PADDING);
        let header_height = self
            .header_height
            .unwrap_or(metrics.text(ESTIMATED_HEADER_HEIGHT) + metrics.spacing(HEADER_GAP));
        let margin = cx.theme().spacing_tokens().lg;
        let frame = padding + px(DIALOG_BORDER);
        let window_size = window.viewport_size();
        let available = size(
            (window_size.width - (margin + frame) * 2.).max(px(0.)),
            (window_size.height - (margin + frame) * 2. - header_height).max(px(0.)),
        );

        // Fit inside the window, but never past one image pixel per display pixel. A
        // document is framed by its first page, so the frame holds while it pages,
        // and each page fits the width and scrolls rather than shrinking its text.
        let image = self
            .pdf
            .as_ref()
            .map_or(self.viewport.image_size, |pdf| pdf.frame)
            / window.scale_factor();
        let scale = if image.width <= px(0.) || image.height <= px(0.) {
            1.
        } else if self.viewport.fit_width {
            (available.width / image.width).min(1.)
        } else {
            (available.width / image.width)
                .min(available.height / image.height)
                .min(1.)
        };
        let viewport = size(
            (image.width * scale)
                .max(metrics.text(MIN_VIEWPORT_WIDTH))
                .min(available.width),
            (image.height * scale)
                .max(metrics.text(MIN_VIEWPORT_HEIGHT))
                .min(available.height),
        );

        PreviewLayout {
            padding,
            dialog_width: viewport.width + frame * 2.,
            viewport,
        }
    }

    fn zoom_from_control(&mut self, factor: f32, cx: &mut Context<Self>) {
        if self.viewport.zoom_by(factor, self.viewport.bounds.center()) {
            cx.notify();
        }
    }

    // Every redraw re-renders the window, so gestures that change nothing
    // (panning an image that already fits, zooming out at Fit) skip it.
    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(UiMetrics::read(cx).text(20.));
        let changed = if event.modifiers.platform {
            self.viewport
                .zoom_by((delta.y.as_f32() * 0.01).exp(), event.position)
        } else {
            self.viewport.pan_by(delta)
        };
        cx.stop_propagation();

        if changed {
            cx.notify();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.control || event.keystroke.modifiers.alt {
            return;
        }

        match event.keystroke.key.as_str() {
            "+" | "=" => self.zoom_from_control(ZOOM_STEP, cx),
            "-" => self.zoom_from_control(1. / ZOOM_STEP, cx),
            "0" => {
                self.viewport.fit();
                cx.notify();
            }
            "left" | "pageup" if self.pdf.is_some() => self.step_page(-1, window, cx),
            "right" | "pagedown" if self.pdf.is_some() => self.step_page(1, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for ImagePreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        let layout = self.layout(window, cx);
        let gap = metrics.spacing(HEADER_GAP);
        let displayed = self.viewport.image_bounds();
        let header_owner = cx.weak_entity();
        let viewport_owner = cx.weak_entity();
        let radius = cx.theme().radius_lg;
        let surface = cx.theme().tokens.background;
        let page_position = self
            .pdf
            .as_ref()
            .map(|pdf| (pdf.shown, pdf.requested, pdf.count));
        let percentage = if self.viewport.scale() > 0. {
            // Encoded image pixels and Retina display pixels coincide at 100%.
            format!(
                "{:.0}%",
                self.viewport.scale() * window.scale_factor() * 100.
            )
        } else {
            "Fit".to_owned()
        };

        v_flex()
            .id("image-preview")
            .w_full()
            .min_w_0()
            .gap(gap)
            .track_focus(&self.focus)
            .key_context("ImagePreview")
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                // Three parts: pages or the name on the left, zoom in the middle,
                // close on the right. The sides share the leftover width equally,
                // which keeps the zoom controls centered.
                h_flex()
                    .relative()
                    .w_full()
                    .items_center()
                    .gap(metrics.spacing(8.))
                    .child(
                        h_flex()
                            .flex_1()
                            .flex_basis(px(0.))
                            .min_w_0()
                            .items_center()
                            .gap(metrics.spacing(4.))
                            .map(|left| match page_position {
                                Some((shown, requested, count)) => left
                                    .child(tooltip(
                                        "preview-previous-page-tooltip",
                                        format!(
                                            "Previous page ({})",
                                            ui_kit::key_label("left", cx)
                                        ),
                                        ui_kit::quiet_icon_button(
                                            Button::new("preview-previous-page"),
                                            cx,
                                        )
                                        .debug_selector(|| "preview-previous-page".to_owned())
                                        .icon(assets::IconName::ChevronLeft)
                                        .accessibility_id("preview.prev-page")
                                        .accessibility_label("Previous page")
                                        .disabled(requested <= 1)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.step_page(-1, window, cx)
                                            }),
                                        ),
                                    ))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!("{shown} of {count}")),
                                    )
                                    .child(tooltip(
                                        "preview-next-page-tooltip",
                                        format!("Next page ({})", ui_kit::key_label("right", cx)),
                                        ui_kit::quiet_icon_button(
                                            Button::new("preview-next-page"),
                                            cx,
                                        )
                                        .debug_selector(|| "preview-next-page".to_owned())
                                        .icon(assets::IconName::ChevronRight)
                                        .accessibility_id("preview.next-page")
                                        .accessibility_label("Next page")
                                        .disabled(requested >= count)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.step_page(1, window, cx)
                                            }),
                                        ),
                                    )),
                                // A PDF's name is already on its card, so only an
                                // image shows one.
                                None => left.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_base()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(self.title.clone()),
                                ),
                            }),
                    )
                    // The button group alone is centered; the zoom level sits with
                    // close, balancing the page controls on the left.
                    .child(
                        div()
                            .debug_selector(|| "preview-zoom-group".to_owned())
                            .flex_none()
                            .child(
                                ButtonGroup::new("preview-zoom")
                                    .outline()
                                    .with_size(metrics.control_size())
                                    .child(
                                        Button::new("preview-zoom-out")
                                            .debug_selector(|| "preview-zoom-out".to_owned())
                                            .icon(assets::IconName::Minus)
                                            .accessibility_id("preview.zoom-out")
                                            .accessibility_label("Zoom out")
                                            .disabled(self.viewport.zoom <= 1.)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.zoom_from_control(1. / ZOOM_STEP, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("preview-zoom-in")
                                            .debug_selector(|| "preview-zoom-in".to_owned())
                                            .icon(assets::IconName::Plus)
                                            .accessibility_id("preview.zoom-in")
                                            .accessibility_label("Zoom in")
                                            .disabled(self.viewport.zoom >= MAX_ZOOM)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.zoom_from_control(ZOOM_STEP, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("preview-fit")
                                            .debug_selector(|| "preview-fit".to_owned())
                                            .icon(assets::IconName::Minimize)
                                            .accessibility_id("preview.fit")
                                            .accessibility_label("Fit in preview")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.viewport.fit();
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .flex_basis(px(0.))
                            .min_w_0()
                            .justify_end()
                            .items_center()
                            .gap(metrics.spacing(8.))
                            // Kit's group takes only buttons, so the keys are named
                            // once, on the zoom level.
                            .child(tooltip(
                                "preview-zoom-keys-tooltip",
                                "Zoom with − and +, fit with 0",
                                div()
                                    .flex_none()
                                    .text_sm()
                                    .text_right()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(percentage),
                            ))
                            .child(tooltip(
                                "preview-close-tooltip",
                                "Close",
                                ui_kit::quiet_icon_button(Button::new("close-image-preview"), cx)
                                    .debug_selector(|| "preview-done".to_owned())
                                    .icon(assets::IconName::Close)
                                    .accessibility_id("preview.close")
                                    .accessibility_label("Close preview")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.abandon_page(window, cx);
                                        window.close_dialog(cx);
                                    })),
                            )),
                    )
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                let _ = header_owner.update(cx, |this, cx| {
                                    let height = Some(bounds.size.height + gap);
                                    if this.header_height != height {
                                        this.header_height = height;
                                        cx.notify();
                                    }
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .id("image-preview-viewport")
                    .debug_selector(|| "image-preview-viewport".to_owned())
                    .relative()
                    .w_full()
                    .h(layout.viewport.height)
                    .flex_shrink_0()
                    .overflow_hidden()
                    .rounded(radius)
                    .bg(cx.theme().muted)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.focus.focus(window, cx);
                        }),
                    )
                    .on_scroll(cx.listener(Self::on_scroll))
                    .when(
                        self.settled
                            && displayed.size.width > px(0.)
                            && displayed.size.height > px(0.),
                        |view| {
                            view.child(
                                img(self.image.clone())
                                    .absolute()
                                    .left(displayed.origin.x)
                                    .top(displayed.origin.y)
                                    .w(displayed.size.width)
                                    .h(displayed.size.height)
                                    .object_fit(ObjectFit::Contain)
                                    // A page fills the frame's width, so its own
                                    // corners round with the frame's.
                                    .when(self.pdf.is_some(), |page| page.rounded(radius)),
                            )
                        },
                    )
                    // GPUI clips to the viewport's rectangle, so a zoomed image
                    // would square the corners; paint them back in the dialog's color.
                    .child({
                        let corner_cache = Rc::clone(&self.corner_cache);
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                let mut cache = corner_cache.borrow_mut();
                                let paths = match cache.as_ref() {
                                    Some((cached_bounds, cached_radius, paths))
                                        if *cached_bounds == bounds && *cached_radius == radius =>
                                    {
                                        paths
                                    }
                                    _ => {
                                        *cache =
                                            Some((bounds, radius, corner_masks(bounds, radius)));
                                        &cache.as_ref().expect("corner masks cached above").2
                                    }
                                };
                                for corner in paths {
                                    window.paint_path(corner.clone(), surface);
                                }
                            },
                        )
                        .absolute()
                        .size_full()
                    })
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                let _ = viewport_owner.update(cx, |this, cx| {
                                    if this.viewport.set_bounds(bounds) {
                                        cx.notify();
                                    } else if !this.settled {
                                        this.settled = true;
                                        cx.notify();
                                    }
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
    }
}

/// The four regions between a rectangle's corners and its rounded outline.
fn corner_masks(bounds: Bounds<Pixels>, radius: Pixels) -> Vec<Path> {
    let radius = radius
        .min(bounds.size.width / 2.)
        .min(bounds.size.height / 2.);
    if radius <= px(0.) {
        return Vec::new();
    }

    let (left, top) = (bounds.left(), bounds.top());
    let (right, bottom) = (bounds.right(), bounds.bottom());
    // Each mask runs from the corner along one edge, then arcs back to the
    // other edge around the rounded outline's center (the counterclockwise
    // sweep on a y-down canvas).
    let corners = [
        (
            point(left, top),
            point(left + radius, top),
            point(left, top + radius),
        ),
        (
            point(right, top),
            point(right, top + radius),
            point(right - radius, top),
        ),
        (
            point(right, bottom),
            point(right - radius, bottom),
            point(right, bottom - radius),
        ),
        (
            point(left, bottom),
            point(left, bottom - radius),
            point(left + radius, bottom),
        ),
    ];

    corners
        .into_iter()
        .filter_map(|(corner, along, back)| {
            let mut builder = PathBuilder::fill();
            builder.move_to(corner);
            builder.line_to(along);
            builder.arc_to(point(radius, radius), px(0.), false, false, back);
            builder.close();

            builder.build().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_fits_its_width_and_opens_at_its_top() {
        let mut page = ImageViewport::page(size(px(1000.), px(2000.)));

        page.set_bounds(Bounds {
            origin: Point::default(),
            size: size(px(400.), px(600.)),
        });

        assert_eq!(page.scale(), 0.4);
        assert_eq!(page.image_bounds().origin.y, px(0.));
        assert!(
            page.pan_by(point(px(0.), px(-100.))),
            "scrolls down the page"
        );
        page.fit();
        assert_eq!(page.image_bounds().origin.y, px(0.));
    }
    use gpui_kit::{
        ImageFormat, InputEvent, Keystroke, Modifiers, MouseDownEvent, MouseMoveEvent,
        MouseUpEvent, ScrollDelta, TestAppContext, VisualTestContext, WeakEntity,
    };
    use std::time::Duration;

    fn test_image() -> Arc<Image> {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../tests/fixtures/image_context.png").to_vec(),
        ))
    }

    fn draw(cx: &mut VisualTestContext) {
        // The first layout reports the viewport; the next paints at its fitted size.
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    #[gpui::test]
    fn a_pdf_keeps_its_frame_across_pages_and_centers_its_zoom(cx: &mut TestAppContext) {
        crate::test_support::init(cx);
        let (window, viewer) =
            crate::test_support::open_window(cx, Some(size(px(500.), px(600.))), |_, cx| {
                let mut preview = ImagePreview::new(
                    "report.pdf".into(),
                    test_image().into(),
                    size(px(1700.), px(2000.)),
                    cx,
                );
                let page = || bgra_image(vec![255; 4], 1, 1).expect("one-pixel page");
                preview.viewport = ImageViewport::page(size(px(1700.), px(2000.)));
                preview.pdf = Some(PdfPages {
                    data: Arc::new(Vec::new()),
                    count: 2,
                    shown: 1,
                    requested: 1,
                    frame: size(px(1700.), px(2000.)),
                    drawn: HashMap::from([
                        (1, (page(), size(px(1700.), px(2000.)))),
                        (2, (page(), size(px(1500.), px(1900.)))),
                    ]),
                    in_flight: HashSet::new(),
                });

                preview
            });
        let mut cx = VisualTestContext::from_window(window, cx);
        draw(&mut cx);
        let first = cx
            .debug_bounds("image-preview-viewport")
            .expect("page frame");
        let zoom = cx.debug_bounds("preview-zoom-group").expect("zoom buttons");

        let shown = |cx: &VisualTestContext| {
            viewer.read_with(cx, |viewer, _| viewer.pdf.as_ref().unwrap().shown)
        };
        let next = cx.debug_bounds("preview-next-page").expect("Next page");
        cx.simulate_click(next.center(), Modifiers::default());
        draw(&mut cx);
        assert_eq!(shown(&cx), 2);
        let second = cx
            .debug_bounds("image-preview-viewport")
            .expect("page frame");

        assert_eq!(first, second, "the frame does not move between pages");
        assert!(
            (zoom.center().x - first.center().x).abs() < px(1.),
            "the zoom buttons are centered: {zoom:?} in {first:?}"
        );

        let previous = cx
            .debug_bounds("preview-previous-page")
            .expect("Previous page");
        cx.simulate_click(previous.center(), Modifiers::default());
        draw(&mut cx);
        assert_eq!(shown(&cx), 1);
    }

    #[gpui::test]
    fn a_pdf_names_the_page_it_shows(cx: &mut TestAppContext) {
        let page_size = size(px(1700.), px(2000.));
        let page = || bgra_image(vec![u8::MAX; 4], 1, 1).expect("a one-pixel page");
        crate::test_support::init(cx);
        let (window, viewer) = crate::test_support::open_window(cx, None, |_, cx| {
            let mut preview =
                ImagePreview::new("report.pdf".into(), test_image().into(), page_size, cx);
            preview.pdf = Some(PdfPages {
                data: Arc::new(Vec::new()),
                count: 3,
                shown: 1,
                requested: 1,
                frame: page_size,
                drawn: HashMap::from([(1, (page(), page_size))]),
                in_flight: HashSet::new(),
            });

            preview
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        let drawn = || Some((page(), page_size));
        type Change<'a> = dyn Fn(&mut ImagePreview, &mut Window, &mut Context<ImagePreview>) + 'a;
        let update = |cx: &mut VisualTestContext, change: &Change<'_>| {
            cx.update(|window, cx| viewer.update(cx, |viewer, cx| change(viewer, window, cx)));
            viewer.read_with(cx, |viewer, _| {
                let pdf = viewer.pdf.as_ref().expect("a PDF");

                (pdf.shown, pdf.requested)
            })
        };

        let failed = update(&mut cx, &|viewer, window, cx| {
            viewer.pdf.as_mut().expect("a PDF").requested = 2;
            viewer.page_drawn(2, None, window, cx);
        });
        assert_eq!(
            failed,
            (1, 1),
            "a failed page keeps the shown page, so it can be retried"
        );

        let overtaken = update(&mut cx, &|viewer, window, cx| {
            viewer.pdf.as_mut().expect("a PDF").requested = 3;
            viewer.page_drawn(2, drawn(), window, cx);
        });
        assert_eq!(
            overtaken,
            (1, 3),
            "a page finishing after a later request is not shown"
        );

        let arrived = update(&mut cx, &|viewer, window, cx| {
            viewer.page_drawn(3, drawn(), window, cx)
        });
        assert_eq!(arrived, (3, 3));

        let cached = update(&mut cx, &|viewer, window, cx| {
            viewer.go_to_page(2, window, cx)
        });
        assert_eq!(
            cached,
            (2, 2),
            "the overtaken page was kept and shows at once"
        );

        let far = update(&mut cx, &|viewer, window, cx| {
            let pdf = viewer.pdf.as_mut().expect("a PDF");
            pdf.count = 10;
            pdf.requested = 9;
            viewer.page_drawn(9, drawn(), window, cx);
        });
        assert_eq!(far, (9, 9));
        viewer.read_with(&cx, |viewer, _| {
            let mut kept = viewer
                .pdf
                .as_ref()
                .expect("a PDF")
                .drawn
                .keys()
                .copied()
                .collect::<Vec<_>>();
            kept.sort_unstable();
            assert_eq!(
                kept,
                [2, 9],
                "pages far from the new one are dropped, except the one on screen until now"
            );
        });

        let first = page();
        let twice = update(&mut cx, &|viewer, window, cx| {
            viewer.pdf.as_mut().expect("a PDF").requested = 8;
            viewer.page_drawn(8, Some((first.clone(), page_size)), window, cx);
            viewer.page_drawn(8, drawn(), window, cx);
        });
        assert_eq!(twice, (8, 8));
        viewer.read_with(&cx, |viewer, _| {
            let (kept, _) = &viewer.pdf.as_ref().expect("a PDF").drawn[&8];

            assert!(
                Arc::ptr_eq(kept, &first),
                "a page drawn twice keeps its first image"
            );
            assert!(
                matches!(&viewer.image, ImageSource::Render(shown) if Arc::ptr_eq(shown, &first)),
                "the kept image is the one shown"
            );
        });
    }

    /// A PDF of `pages` blank pages, with offsets Core Graphics repairs.
    fn blank_pdf(pages: usize) -> Arc<Vec<u8>> {
        let kids = (0..pages)
            .map(|page| format!("{} 0 R ", page + 3))
            .collect::<String>();
        let mut pdf = format!(
            "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [{kids}] /Count {pages} >> endobj\n"
        );
        for page in 0..pages {
            pdf.push_str(&format!(
                "{} 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj\n",
                page + 3
            ));
        }
        pdf.push_str("trailer << /Root 1 0 R >>\n%%EOF\n");

        Arc::new(pdf.into_bytes())
    }

    /// Opens an empty window, and returns the preview last created in it.
    fn preview_window(
        cx: &mut TestAppContext,
    ) -> (VisualTestContext, Rc<RefCell<WeakEntity<ImagePreview>>>) {
        let newest = Rc::new(RefCell::new(WeakEntity::new_invalid()));
        crate::test_support::init(cx);
        cx.update(|cx| {
            let newest = Rc::clone(&newest);
            cx.observe_new(move |_: &mut ImagePreview, _, cx| {
                *newest.borrow_mut() = cx.weak_entity();
            })
            .detach();
        });
        let (window, _) = crate::test_support::open_window(cx, None, |_, _| gpui_kit::Empty);
        let mut cx = VisualTestContext::from_window(window, cx);
        draw(&mut cx);

        (cx, newest)
    }

    /// Opens a PDF as a card click does, and lets its dialog finish fading in.
    fn open_pdf(data: Arc<Vec<u8>>, pages: usize, cx: &mut VisualTestContext) {
        cx.update(|window, cx| show_pdf("report.pdf".into(), data, pages, window, cx));
        cx.run_until_parked();
        draw(cx);
        cx.executor().advance_clock(Duration::from_millis(500));
        draw(cx);
    }

    /// Presses `keys` without letting any page finish drawing in between.
    fn press_at_once(keys: &[&'static str], cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            for key in keys {
                window.dispatch_keystroke(Keystroke::parse(key).expect("a key"), cx);
            }
        });
    }

    /// The page on screen and the page last asked for.
    fn pages(newest: &RefCell<WeakEntity<ImagePreview>>, cx: &VisualTestContext) -> (usize, usize) {
        let viewer = newest.borrow().upgrade().expect("an open preview");

        viewer.read_with(cx, |viewer, _| {
            let pdf = viewer.pdf.as_ref().expect("a PDF");

            (pdf.shown, pdf.requested)
        })
    }

    fn notice_count(cx: &mut VisualTestContext) -> usize {
        cx.update(|window, cx| window.notifications(cx).len())
    }

    /// Lets a dismissed notice leave, well before one still up would hide itself.
    fn finish_notice_exit(cx: &mut VisualTestContext) {
        for _ in 0..2 {
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn a_pdf_whose_first_page_fails_says_so_until_it_opens(cx: &mut TestAppContext) {
        let (mut cx, _) = preview_window(cx);

        for _ in 0..2 {
            open_pdf(Arc::new(b"not a pdf".to_vec()), 1, &mut cx);

            assert_eq!(notice_count(&mut cx), 1, "one notice, however many tries");
            assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        }

        open_pdf(blank_pdf(1), 1, &mut cx);
        finish_notice_exit(&mut cx);

        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(notice_count(&mut cx), 0, "opening it clears the notice");
    }

    #[gpui::test]
    fn a_failed_pdf_does_not_cover_a_new_preview(cx: &mut TestAppContext) {
        let (mut cx, _) = preview_window(cx);
        let invalid = Arc::new(b"not a pdf".to_vec());
        let image = bgra_image(vec![u8::MAX; 4], 1, 1).expect("one pixel");

        cx.update(|window, cx| {
            show_pdf("old.pdf".into(), invalid, 1, window, cx);
            show_rendered("Diagram".into(), image, window, cx);
        });
        cx.run_until_parked();
        draw(&mut cx);
        finish_notice_exit(&mut cx);

        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(
            notice_count(&mut cx),
            0,
            "an earlier PDF failure stays quiet once another preview is open"
        );
    }

    #[gpui::test]
    fn opening_another_preview_clears_an_earlier_pdf_failure(cx: &mut TestAppContext) {
        let (mut cx, _) = preview_window(cx);
        open_pdf(Arc::new(b"not a pdf".to_vec()), 1, &mut cx);
        assert_eq!(notice_count(&mut cx), 1);

        cx.update(|window, cx| {
            show(
                "Screenshot".into(),
                test_image(),
                size(px(100.), px(100.)),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        draw(&mut cx);
        finish_notice_exit(&mut cx);

        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(notice_count(&mut cx), 0);
    }

    #[gpui::test]
    fn a_requested_page_that_fails_says_so_until_it_is_shown(cx: &mut TestAppContext) {
        let (mut cx, newest) = preview_window(cx);
        open_pdf(blank_pdf(1), 2, &mut cx);
        assert_eq!(notice_count(&mut cx), 0);

        for _ in 0..2 {
            cx.simulate_keystrokes("right");

            assert_eq!(notice_count(&mut cx), 1, "one notice, however many tries");
            assert_eq!(
                pages(&newest, &cx),
                (1, 1),
                "the shown page keeps its number"
            );
        }

        let viewer = newest.borrow().upgrade().expect("an open preview");
        viewer.update(&mut cx, |viewer, _| {
            viewer.pdf.as_mut().expect("a PDF").data = blank_pdf(2);
        });
        cx.simulate_keystrokes("right");
        finish_notice_exit(&mut cx);

        assert_eq!(pages(&newest, &cx), (2, 2));
        assert_eq!(notice_count(&mut cx), 0, "showing it clears the notice");
    }

    #[gpui::test]
    fn a_failed_page_the_reader_left_stays_quiet(cx: &mut TestAppContext) {
        let (mut cx, newest) = preview_window(cx);
        open_pdf(blank_pdf(1), 2, &mut cx);

        press_at_once(&["right", "left"], &mut cx);
        cx.run_until_parked();

        assert_eq!(notice_count(&mut cx), 0);
        assert_eq!(pages(&newest, &cx), (1, 1));

        press_at_once(&["right", "left", "right"], &mut cx);
        cx.run_until_parked();

        assert_eq!(
            notice_count(&mut cx),
            1,
            "a page asked for again is current"
        );
    }

    #[gpui::test]
    fn closing_a_pdf_silences_its_failed_page(cx: &mut TestAppContext) {
        let (mut cx, newest) = preview_window(cx);
        let click_close = |cx: &mut VisualTestContext| {
            let position = cx.debug_bounds("preview-done").expect("Close").center();
            cx.update(|window, cx| {
                window.dispatch_event(
                    MouseDownEvent {
                        position,
                        button: MouseButton::Left,
                        click_count: 1,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseUpEvent {
                        position,
                        button: MouseButton::Left,
                        click_count: 1,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            });
        };
        let press_escape = |cx: &mut VisualTestContext| press_at_once(&["escape"], cx);
        let ways: [&dyn Fn(&mut VisualTestContext); 2] = [&press_escape, &click_close];

        for close in ways {
            open_pdf(blank_pdf(1), 2, &mut cx);
            press_at_once(&["right"], &mut cx);
            close(&mut cx);
            assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
            cx.run_until_parked();

            assert!(
                newest.borrow().upgrade().is_some(),
                "the page fails while the preview is still fading out"
            );
            assert_eq!(notice_count(&mut cx), 0, "a closed preview says nothing");
            finish_notice_exit(&mut cx);
            draw(&mut cx);

            open_pdf(blank_pdf(1), 2, &mut cx);
            cx.simulate_keystrokes("right");
            draw(&mut cx);
            assert_eq!(notice_count(&mut cx), 1);
            close(&mut cx);
            finish_notice_exit(&mut cx);
            draw(&mut cx);

            assert_eq!(notice_count(&mut cx), 0, "closing takes the notice along");
        }
    }

    #[gpui::test]
    fn rendered_controls_and_native_gestures_update_the_same_viewport(cx: &mut TestAppContext) {
        crate::test_support::init(cx);
        let (window, viewer) =
            crate::test_support::open_window(cx, Some(size(px(400.), px(600.))), |_, cx| {
                ImagePreview::new(
                    "Screenshot".into(),
                    test_image().into(),
                    size(px(1000.), px(1000.)),
                    cx,
                )
            });
        let mut cx = VisualTestContext::from_window(window, cx);
        draw(&mut cx);
        let zoom_in = cx
            .debug_bounds("preview-zoom-in")
            .expect("zoom-in button bounds")
            .center();
        let zoom_out = cx
            .debug_bounds("preview-zoom-out")
            .expect("zoom-out button bounds")
            .center();
        let fit = cx
            .debug_bounds("preview-fit")
            .expect("Fit button bounds")
            .center();
        let viewport_bounds = cx
            .debug_bounds("image-preview-viewport")
            .expect("preview viewport");
        let pointer = viewport_bounds.center() + point(px(40.), px(0.));

        cx.simulate_click(zoom_in, Modifiers::default());
        draw(&mut cx);

        cx.read(|cx| {
            assert!(
                viewer.read(cx).viewport.zoom > 1.,
                "real zoom button changes state"
            )
        });

        cx.simulate_click(zoom_out, Modifiers::default());
        draw(&mut cx);
        cx.read(|cx| assert_eq!(viewer.read(cx).viewport.zoom, 1.));
        cx.simulate_click(zoom_in, Modifiers::default());
        draw(&mut cx);

        let before = cx.read(|cx| viewer.read(cx).viewport);
        cx.simulate_event(MouseMoveEvent {
            position: pointer,
            ..Default::default()
        });
        cx.simulate_event(ScrollEvent {
            position: pointer,
            delta: ScrollDelta::Pixels(point(px(0.), px(20.))),
            modifiers: Modifiers {
                platform: true,
                ..Default::default()
            },
            ..Default::default()
        });
        draw(&mut cx);
        let after_wheel = cx.read(|cx| viewer.read(cx).viewport);
        let before_point =
            (pointer - before.bounds.origin - before.image_bounds().origin) / before.scale();
        let after_point = (pointer - after_wheel.bounds.origin - after_wheel.image_bounds().origin)
            / after_wheel.scale();

        assert!(after_wheel.zoom > before.zoom);
        assert!((before_point.x - after_point.x).abs() < px(0.001));
        assert!((before_point.y - after_point.y).abs() < px(0.001));

        cx.update(|_, cx| cx.set_reduce_motion(true));

        cx.simulate_event(ScrollEvent {
            position: pointer,
            delta: ScrollDelta::Pixels(point(px(-20.), px(10.))),
            ..Default::default()
        });
        draw(&mut cx);
        let after_pan = cx.read(|cx| viewer.read(cx).viewport);

        assert_eq!(after_pan.zoom, after_wheel.zoom);
        assert_ne!(after_pan.pan, after_wheel.pan);

        cx.simulate_click(fit, Modifiers::default());
        draw(&mut cx);

        cx.read(|cx| {
            assert_eq!(viewer.read(cx).viewport.zoom, 1.);
            assert_eq!(viewer.read(cx).viewport.pan, Point::default());
        });

        cx.simulate_click(viewport_bounds.center(), Modifiers::default());
        cx.simulate_keystrokes("=");
        draw(&mut cx);
        cx.read(|cx| assert!(viewer.read(cx).viewport.zoom > 1.));
        cx.simulate_keystrokes("-");
        draw(&mut cx);
        cx.read(|cx| assert_eq!(viewer.read(cx).viewport.zoom, 1.));
        cx.simulate_keystrokes("=");
        cx.simulate_keystrokes("0");
        draw(&mut cx);
        cx.read(|cx| assert_eq!(viewer.read(cx).viewport.zoom, 1.));

        let dialog_viewer = cx.update(|window, cx| {
            open(
                "Screenshot".into(),
                test_image().into(),
                size(px(1000.), px(1000.)),
                window,
                cx,
            )
        });
        draw(&mut cx);
        cx.update(|window, cx| assert!(window.has_active_dialog(cx)));
        let dialog = cx.debug_bounds("dialog-0").expect("preview dialog surface");
        let viewport = cx
            .debug_bounds("image-preview-viewport")
            .expect("dialog image viewport");
        let done = cx.debug_bounds("preview-done").expect("Done button bounds");
        let padding = cx.read(|cx| UiMetrics::read(cx).spacing(DIALOG_PADDING));

        assert!(viewport.left() >= dialog.left() && viewport.right() <= dialog.right());
        assert!(viewport.top() >= dialog.top() && viewport.bottom() <= dialog.bottom());
        assert!(
            (viewport.size.width - viewport.size.height).abs() < px(1.),
            "a square image gets a square image area, not a letterbox: {viewport:?}"
        );
        assert!(
            dialog.bottom() - viewport.bottom() <= padding + px(1.),
            "no footer or spare space below the image: dialog {dialog:?}, image {viewport:?}"
        );
        assert!(
            done.top() >= dialog.top() && done.bottom() < viewport.top(),
            "Done sits in the header row: {done:?}"
        );
        assert!(
            done.size.width < viewport.size.width / 2.,
            "Done keeps its natural width: {done:?}"
        );
        assert!(
            (done.right() - viewport.right()).abs() < px(1.),
            "Done lines up with the image's right edge: {done:?} vs {viewport:?}"
        );

        cx.simulate_event(MouseMoveEvent {
            position: viewport.center(),
            ..Default::default()
        });
        cx.simulate_event(ScrollEvent {
            position: viewport.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(20.))),
            modifiers: Modifiers {
                platform: true,
                ..Default::default()
            },
            ..Default::default()
        });
        draw(&mut cx);

        cx.read(|cx| {
            let zoom = dialog_viewer.read(cx).viewport.zoom;

            assert!(
                zoom > 1.1,
                "Command-scroll zooms the preview inside its dialog: {zoom}"
            )
        });

        cx.simulate_keystrokes("escape");
        draw(&mut cx);

        cx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "Escape retains normal dialog dismissal"
            )
        });

        cx.update(|window, cx| {
            show(
                "Screenshot".into(),
                test_image(),
                size(px(1000.), px(1000.)),
                window,
                cx,
            )
        });
        draw(&mut cx);
        let done = cx
            .debug_bounds("preview-done")
            .expect("Done button bounds")
            .center();
        cx.simulate_click(done, Modifiers::default());
        draw(&mut cx);

        cx.update(|window, cx| assert!(!window.has_active_dialog(cx), "Done closes the preview"));
    }

    fn viewport() -> ImageViewport {
        let mut viewport = ImageViewport::new(size(px(2000.), px(1000.)));
        viewport.set_bounds(Bounds {
            origin: point(px(20.), px(30.)),
            size: size(px(400.), px(300.)),
        });

        viewport
    }

    #[test]
    fn zoom_and_pan_keep_content_in_bounds_and_fit_recenters() {
        let mut viewport = viewport();
        viewport.zoom_by(100., viewport.bounds.center());
        viewport.pan_by(point(px(100000.), px(-100000.)));
        let displayed = viewport.image_bounds();

        assert_eq!(viewport.zoom, MAX_ZOOM);
        assert_eq!(displayed.left(), px(0.));
        assert_eq!(displayed.bottom(), viewport.bounds.size.height);

        viewport.zoom_by(0.001, viewport.bounds.center());

        assert_eq!(viewport.zoom, 1.);
        assert_eq!(viewport.pan, Point::default());
        assert_eq!(viewport.image_bounds().center(), point(px(200.), px(150.)));
        assert!(
            !viewport.pan_by(point(px(0.), px(40.))),
            "panning an image that fits changes nothing, so it skips a redraw"
        );
        assert!(!viewport.zoom_by(0.5, viewport.bounds.center()));

        viewport.zoom_by(3., viewport.bounds.center());
        viewport.pan_by(point(px(-30.), px(50.)));
        viewport.fit();

        assert_eq!(viewport.zoom, 1.);
        assert_eq!(viewport.pan, Point::default());
    }

    #[test]
    fn corner_masks_cover_only_what_lies_outside_the_rounded_outline() {
        use gpui_kit::{ContentMask, PaintedPath, rgb};

        let bounds = Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(300.), px(200.)),
        };
        let radius = px(12.);

        let masks = corner_masks(bounds, radius);
        let expected = 12f32.powi(2) * (1. - std::f32::consts::FRAC_PI_4);
        assert_eq!(masks.len(), 4);
        for mask in masks {
            let path = PaintedPath::new(mask, 1., ContentMask { bounds }, rgb(0).into());
            let mut paints = Vec::new();
            let mut curves = Vec::new();
            path.append_to(&mut paints, &mut curves, &mut Vec::new());

            let size = paints[0].bounds.size;
            assert!(size.width.0 <= 12.01 && size.height.0 <= 12.01);

            // Integrate x dy along each quadratic, restoring the original
            // direction. A curve can be listed in more than one render tile.
            let area = curves
                .iter()
                .enumerate()
                .filter(|(i, curve)| !curves[..*i].contains(curve))
                .map(|(_, curve)| {
                    let chord = (curve.p0.x + curve.p1.x) * (curve.p1.y - curve.p0.y) / 2.;
                    let bend = (curve.b.x * curve.a.y - curve.a.x * curve.b.y) / 6.;

                    curve.sign * (chord + bend)
                })
                .sum::<f32>()
                .abs();

            assert!(
                (area - expected).abs() < 1.5,
                "mask area {area}, expected {expected}"
            );
        }
        assert!(corner_masks(bounds, px(0.)).is_empty());
    }

    #[test]
    fn resizing_and_nonoverflowing_axes_cannot_leave_the_image_offscreen() {
        let mut viewport = ImageViewport::new(size(px(200.), px(1000.)));
        viewport.set_bounds(Bounds {
            origin: Point::default(),
            size: size(px(400.), px(300.)),
        });
        viewport.zoom_by(2., viewport.bounds.center());
        viewport.pan_by(point(px(200.), px(-1000.)));

        assert_eq!(viewport.pan.x, px(0.));
        assert_eq!(viewport.image_bounds().bottom(), px(300.));

        viewport.set_bounds(Bounds {
            origin: Point::default(),
            size: size(px(250.), px(200.)),
        });

        assert_eq!(viewport.pan.x, px(0.));
        assert_eq!(viewport.image_bounds().bottom(), px(200.));
    }
}
