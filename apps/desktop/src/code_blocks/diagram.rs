//! Mermaid fences drawn as images.
//!
//! `bezel-mermaid` lays the source out as SVG in the interface palette, then
//! GPUI's own SVG renderer (the resvg build GPUI already links) rasterizes it
//! at the display's pixel density. Both steps run off the main thread.
//!
//! Inline, a drawing wider than the reply is scaled down to fit. Clicking it,
//! or the code block's Expand button, opens the same layout at full size in
//! the zoomable image preview.

use std::{fmt, sync::Arc, time::Duration};

use gpui_kit::component::ActiveTheme;
use gpui_kit::{
    App, Context, CursorStyle, DevicePixels, Hsla, IntoElement, ObjectFit, Pixels, Render,
    RenderImage, Rgba, Size, SvgRenderer, SvgSize, Task, Window, canvas, div, img, prelude::*, px,
    size,
};

use crate::appearance::UiMetrics;

/// Fence languages drawn as diagrams.
const MERMAID_LANGUAGES: [&str; 2] = ["mermaid", "mmd"];

/// Mermaid's own limit on flowchart edges; `A & B --> C & D` multiplies.
const MAX_EDGES: usize = 500;

/// Largest SVG accepted from the layout step, in UTF-16 units.
const OUTPUT_LIMIT: usize = 1_000_000;

/// The family labels are drawn in. The layout measures with Arial's advances,
/// and Helvetica shares them, so labels fit the boxes drawn around them.
const FONT_FAMILY: &str = "Helvetica";

/// Pause before redrawing a source that changed, so a streamed fence is
/// redrawn a few times per second rather than for every token.
const REDRAW_DELAY: Duration = Duration::from_millis(200);

/// Width changes smaller than this reuse the current layout.
const WIDTH_STEP: f32 = 16.;

/// Width assumed before the block has been laid out once.
const FALLBACK_WIDTH: f32 = 440.;

/// Most pixels in a preview raster: 64 MB of BGRA, held while it is open.
const PREVIEW_PIXEL_LIMIT: f32 = 16_000_000.;

/// Longest preview raster side; GPUI's SVG rasterizer caps sides here too.
const PREVIEW_SIDE_LIMIT: f32 = 8192.;

pub(crate) fn is_mermaid(language: &str) -> bool {
    let language = language.trim();

    MERMAID_LANGUAGES
        .iter()
        .any(|name| language.eq_ignore_ascii_case(name))
}

/// The interface colours a drawing uses, as `bezel-mermaid` tokens.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Palette(mermaid::Colors);

impl Palette {
    fn from_theme(cx: &App) -> Self {
        let theme = cx.theme();
        let chart = [
            theme.chart_1,
            theme.chart_2,
            theme.chart_3,
            theme.chart_4,
            theme.chart_5,
        ];

        Self(mermaid::Colors {
            // Edge labels are cut out of the line with this fill, so it matches
            // the code-block surface the drawing sits on.
            bg: rgba(theme.muted),
            fg: rgba(theme.foreground),
            muted: rgba(theme.muted_foreground),
            line: rgba(theme.muted_foreground),
            surface: rgba(theme.secondary),
            surface_alt: rgba(theme.background),
            border: rgba(theme.border),
            accent: rgba(theme.primary),
            critical: rgba(theme.danger),
            series: std::array::from_fn(|index| rgba(chart[index % chart.len()])),
        })
    }
}

fn rgba(color: Hsla) -> mermaid::Rgba {
    let Rgba { r, g, b, a } = color.to_rgb();
    let channel = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;

    [channel(r), channel(g), channel(b), channel(a)]
}

/// Everything a drawing depends on; a change to any of it draws again.
#[derive(Clone, Debug, PartialEq)]
struct DrawRequest {
    source: String,
    palette: Palette,
    font_size: f32,
    max_width: f32,
    scale_factor: f32,
}

/// A drawing laid out as SVG, before rasterizing.
#[derive(Debug)]
struct Layout {
    svg: String,
    kind: &'static str,
    width: f32,
    height: f32,
}

#[derive(Debug)]
enum DrawError {
    Mermaid(mermaid::Error),
    Empty,
    Svg(String),
}

impl fmt::Display for DrawError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mermaid(error) if error.line > 0 => {
                write!(f, "line {}: {}", error.line, error.message)
            }
            Self::Mermaid(error) => f.write_str(&error.message),
            Self::Empty => f.write_str("the diagram has no size"),
            Self::Svg(message) => write!(f, "the drawing could not be rasterized: {message}"),
        }
    }
}

/// Mermaid emits the size used for layout, including diagram overrides, as `font:Npx sans-serif`.
fn root_font_size(svg: &str) -> Option<f32> {
    let (root, _) = svg.split_once('>')?;
    let (_, font) = root.split_once(";font:")?;
    let (size, _) = font.split_once("px ")?;
    let size = size.parse::<f32>().ok()?;

    (size.is_finite() && size > 0.).then_some(size)
}

/// Sets the inherited font on the SVG root because `usvg` stops parsing the
/// root style at Mermaid's CSS custom properties, before it reaches the font.
fn layout(request: &DrawRequest) -> Result<Layout, DrawError> {
    let options = mermaid::Options {
        font_family: Some(FONT_FAMILY.to_owned()),
        font_size: f64::from(request.font_size),
        max_width: Some(f64::from(request.max_width)),
        max_edges: MAX_EDGES,
        output_limit: OUTPUT_LIMIT,
        // Model output must not make the rasterizer read files or follow links.
        links: false,
        images: false,
        colors: Some(request.palette.0.clone()),
        ..Default::default()
    };
    let drawing = mermaid::render(&request.source, &options, &mermaid::Metrics)
        .map_err(DrawError::Mermaid)?;
    if !(drawing.width > 0. && drawing.height > 0.) {
        return Err(DrawError::Empty);
    }

    let font_size = root_font_size(&drawing.svg).unwrap_or(request.font_size);
    let svg = drawing.svg.replacen(
        "<svg ",
        &format!("<svg font-family=\"{FONT_FAMILY}\" font-size=\"{font_size}\" "),
        1,
    );

    Ok(Layout {
        svg,
        kind: drawing.kind.name(),
        width: drawing.width as f32,
        height: drawing.height as f32,
    })
}

/// A rasterized drawing and the size it is shown at, in points.
#[derive(Clone)]
struct Drawn {
    image: Arc<RenderImage>,
    kind: &'static str,
    width: Pixels,
    height: Pixels,
    /// The laid-out SVG, kept so the preview can rasterize it at full size.
    svg: Arc<str>,
    natural: Size<f32>,
}

fn draw(request: &DrawRequest, renderer: &SvgRenderer) -> Result<Drawn, DrawError> {
    let layout = layout(request)?;
    let fit = (request.max_width / layout.width).min(1.);
    let width = layout.width * fit;
    let height = layout.height * fit;
    let device = size(
        DevicePixels((width * request.scale_factor).round().max(1.) as i32),
        DevicePixels((height * request.scale_factor).round().max(1.) as i32),
    );
    let image = rasterize(&layout.svg, device, renderer)?;

    Ok(Drawn {
        image,
        kind: layout.kind,
        width: px(width),
        height: px(height),
        svg: layout.svg.into(),
        natural: size(layout.width, layout.height),
    })
}

fn rasterize(
    svg: &str,
    device: Size<DevicePixels>,
    renderer: &SvgRenderer,
) -> Result<Arc<RenderImage>, DrawError> {
    let parsed = renderer
        .parse_svg(svg.as_bytes())
        .map_err(|error| DrawError::Svg(error.to_string()))?;

    renderer
        .render_parsed(&parsed, SvgSize::Size(device))
        .map_err(|error| DrawError::Svg(error.to_string()))
}

/// The preview raster size: the drawing at full size and display density, so
/// the preview's 100% shows labels at reply text size, unless that exceeds
/// the pixel or side limit.
fn preview_size(natural: Size<f32>, scale_factor: f32) -> Size<DevicePixels> {
    let width = natural.width * scale_factor;
    let height = natural.height * scale_factor;
    let limit = (PREVIEW_PIXEL_LIMIT / (width * height))
        .sqrt()
        .min(PREVIEW_SIDE_LIMIT / width.max(height))
        .min(1.);

    size(
        DevicePixels((width * limit).round().max(1.) as i32),
        DevicePixels((height * limit).round().max(1.) as i32),
    )
}

/// Pause before saying a source does not draw.
const FAILURE_NOTICE_DELAY: Duration = Duration::from_secs(1);

enum State {
    Waiting,
    Drawn {
        drawn: Drawn,
        /// The source the drawing shows.
        source: String,
        /// Why a later version of the source did not draw.
        stale: Option<Failure>,
    },
    Failed(Failure),
}

struct Failure {
    message: String,
    visible: bool,
}

impl Failure {
    fn hidden(error: &DrawError) -> Self {
        Self {
            message: error.to_string(),
            visible: false,
        }
    }
}

/// One Mermaid fence. The code block owns it and shows its source instead
/// until a drawing exists, or when drawing fails.
pub(crate) struct DiagramView {
    source: String,
    state: State,
    /// The request the current state answers, or the one being drawn.
    requested: Option<DrawRequest>,
    available_width: Option<Pixels>,
    drawing: Option<Task<()>>,
    /// The full-size raster being drawn for the preview.
    expanding: Option<Task<()>>,
    expand_failed: bool,
    on_resize: super::ResizeCallback,
}

impl DiagramView {
    pub fn new(
        source: &str,
        on_resize: super::ResizeCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // GPUI keeps rasterized images in its sprite atlas until they are dropped.
        cx.on_release_in(window, |this, window, _| {
            if let State::Drawn { drawn, .. } = &this.state {
                let _ = window.drop_image(drawn.image.clone());
            }
        })
        .detach();

        Self {
            source: source.to_owned(),
            state: State::Waiting,
            requested: None,
            available_width: None,
            drawing: None,
            expanding: None,
            expand_failed: false,
            on_resize,
        }
    }

    pub fn is_drawn(&self) -> bool {
        matches!(self.state, State::Drawn { .. })
    }

    /// Why the source does not draw, once that is worth showing.
    pub fn failure(&self) -> Option<&str> {
        match &self.state {
            State::Failed(Failure {
                message,
                visible: true,
            })
            | State::Drawn {
                stale:
                    Some(Failure {
                        message,
                        visible: true,
                    }),
                ..
            } => Some(message),
            State::Waiting | State::Failed(_) | State::Drawn { .. } => None,
        }
    }

    #[cfg(test)]
    pub(super) fn replace_preview_svg(&mut self, svg: Arc<str>) -> Arc<str> {
        let State::Drawn { drawn, .. } = &mut self.state else {
            panic!("expected a rendered diagram");
        };

        std::mem::replace(&mut drawn.svg, svg)
    }

    /// Opens the drawing at full size in the zoomable image preview. The
    /// preview gets its own raster, so closing it cannot blank this one.
    pub fn expand(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let State::Drawn { drawn, .. } = &self.state else {
            return;
        };
        if self.expanding.is_some() {
            return;
        }

        let svg = drawn.svg.clone();
        let device = preview_size(drawn.natural, window.scale_factor());
        let title = format!("Mermaid {} diagram", drawn.kind);
        let renderer = cx.svg_renderer();
        self.expanding = Some(cx.spawn_in(window, async move |view, cx| {
            let result = cx
                .background_spawn(async move { rasterize(&svg, device, &renderer) })
                .await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.expanding = None;
                if this.expand_failed != result.is_err() {
                    this.expand_failed = result.is_err();
                    (this.on_resize)(cx);
                    cx.notify();
                }

                match result {
                    Ok(image) => {
                        crate::image_preview::show_rendered(title.into(), image, window, cx)
                    }
                    // The same SVG drew inline, so only an allocation can fail here. The
                    // error can quote the SVG, which holds reply text, so it is not logged.
                    Err(_) => {
                        tracing::warn!(target: "halfstep::diagnostics", parent: None, "diagram preview not drawn")
                    }
                }
            });
        }));
    }

    /// Draws again when the source, palette, text size, width or display
    /// density changed since the last request.
    pub fn sync(&mut self, source: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.source != source {
            source.clone_into(&mut self.source);

            if std::mem::take(&mut self.expand_failed) {
                let on_resize = self.on_resize.clone();
                cx.defer(move |cx| on_resize(cx));
                cx.notify();
            }
        }
        let metrics = UiMetrics::read(cx);
        let available = self.available_width.map_or(FALLBACK_WIDTH, f32::from);
        let max_width = (available / WIDTH_STEP).floor().max(1.) * WIDTH_STEP;
        let font_size = metrics.body_font_size;
        let scale_factor = window.scale_factor();
        let palette = Palette::from_theme(cx);
        if let Some(previous) = &self.requested
            && previous.source == self.source
            && previous.max_width == max_width
            && previous.font_size == font_size
            && previous.scale_factor == scale_factor
            && previous.palette == palette
        {
            return;
        }

        let request = DrawRequest {
            source: self.source.clone(),
            palette,
            font_size,
            max_width,
            scale_factor,
        };

        // A first drawing starts at once; later ones wait for the source to settle.
        let delay = self.requested.is_some().then_some(REDRAW_DELAY);
        self.requested = Some(request.clone());
        let renderer = cx.svg_renderer();
        self.drawing = Some(cx.spawn_in(window, async move |view, cx| {
            if let Some(delay) = delay {
                cx.background_executor().timer(delay).await;
            }
            let (request, result) = cx
                .background_spawn(async move {
                    let result = draw(&request, &renderer);
                    (request, result)
                })
                .await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.finish(request, result, window, cx)
            });
        }));
    }

    fn finish(
        &mut self,
        request: DrawRequest,
        result: Result<Drawn, DrawError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drawing = None;
        self.expand_failed = false;

        let state = std::mem::replace(&mut self.state, State::Waiting);
        self.state = match (result, state) {
            (Ok(drawn), previous) => {
                if let State::Drawn {
                    drawn: previous,
                    source,
                    ..
                } = previous
                {
                    if source != request.source {
                        self.expanding = None;
                    }

                    let _ = window.drop_image(previous.image);
                }

                State::Drawn {
                    drawn,
                    source: request.source,
                    stale: None,
                }
            }
            // A source that grew past a drawable version is usually still
            // streaming: keep the last drawing.
            (Err(error), State::Drawn { drawn, source, .. })
                if request.source.starts_with(&source) =>
            {
                State::Drawn {
                    drawn,
                    source,
                    stale: Some(Failure::hidden(&error)),
                }
            }
            (Err(error), previous) => {
                if let State::Drawn {
                    drawn: previous, ..
                } = previous
                {
                    self.expanding = None;
                    let _ = window.drop_image(previous.image);
                }

                State::Failed(Failure::hidden(&error))
            }
        };
        if !matches!(self.state, State::Drawn { stale: None, .. }) {
            self.drawing = Some(self.reveal_failure(cx));
        }
        (self.on_resize)(cx);
        cx.notify();
    }

    /// Mentions the error only if the source stays this way, so a fence that
    /// fails while it is still streaming does not flash one.
    fn reveal_failure(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async |view, cx| {
            cx.background_executor().timer(FAILURE_NOTICE_DELAY).await;
            let _ = view.update(cx, |this, cx| {
                let failure = match &mut this.state {
                    State::Failed(failure)
                    | State::Drawn {
                        stale: Some(failure),
                        ..
                    } => failure,
                    State::Waiting | State::Drawn { stale: None, .. } => return,
                };
                failure.visible = true;
                (this.on_resize)(cx);
                cx.notify();
            });
        })
    }

    fn set_available_width(&mut self, width: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self
            .available_width
            .is_none_or(|current| (f32::from(current) - f32::from(width)).abs() >= WIDTH_STEP);
        if changed {
            self.available_width = Some(width);
            let source = self.source.clone();
            self.sync(&source, window, cx);
        }
    }
}

impl Render for DiagramView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        let inset = metrics.spacing(8.);
        let owner = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, window, cx| {
                let _ = owner.update(cx, |this, cx| {
                    this.set_available_width(bounds.size.width - inset * 2., window, cx);
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let content = match &self.state {
            State::Drawn { drawn, .. } => div().flex().justify_center().child(
                div()
                    .id("diagram-image")
                    .debug_selector(|| "diagram-image".to_owned())
                    .cursor(CursorStyle::PointingHand)
                    .on_click(cx.listener(|this, _, window, cx| this.expand(window, cx)))
                    .child(
                        img(drawn.image.clone())
                            .w(drawn.width)
                            .h(drawn.height)
                            .object_fit(ObjectFit::Contain)
                            .aria_label(format!("Mermaid {} diagram", drawn.kind)),
                    ),
            ),
            State::Waiting | State::Failed(_) => div(),
        };

        div()
            .relative()
            .w_full()
            .min_w_0()
            .px(inset)
            .py(inset)
            .when(self.expand_failed, |block| {
                block.child(
                    div()
                        .id("diagram-expand-failure")
                        .debug_selector(|| "diagram-expand-failure".to_owned())
                        .role(gpui_kit::Role::Status)
                        .pb(metrics.spacing(4.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Could not expand the diagram. Try again."),
                )
            })
            .child(content)
            .child(measure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(source: &str, max_width: f32) -> DrawRequest {
        DrawRequest {
            source: source.to_owned(),
            palette: Palette(mermaid::Colors {
                bg: [0x29, 0x2e, 0x34, 255],
                fg: [0xf0, 0xf2, 0xf4, 255],
                muted: [0xa2, 0xa9, 0xb2, 255],
                line: [0xa2, 0xa9, 0xb2, 255],
                surface: [0x1c, 0x1f, 0x23, 255],
                surface_alt: [0x11, 0x13, 0x15, 255],
                border: [0x33, 0x38, 0x3e, 255],
                accent: [0xd5, 0xda, 0xe0, 255],
                critical: [0xe5, 0x6b, 0x6b, 255],
                series: [[0x7f, 0xa7, 0xd9, 255]; 8],
            }),
            font_size: 14.,
            max_width,
            scale_factor: 2.,
        }
    }

    /// In these single-label fixtures only the text is bright against the dark palette.
    fn first_ink_band_height(image: &RenderImage) -> usize {
        let size = image.size(0);
        let width = usize::try_from(size.width.0).expect("positive image width");
        let bytes = image.as_bytes(0).expect("rendered image frame");
        let (pixels, _) = bytes.as_chunks::<4>();
        let has_ink = |row: &[[u8; 4]]| {
            row.iter()
                .any(|bgra| bgra.iter().all(|&channel| channel >= 200))
        };

        pixels
            .chunks_exact(width)
            .map(has_ink)
            .skip_while(|&ink| !ink)
            .take_while(|&ink| ink)
            .count()
    }

    #[test]
    fn mermaid_fences_are_recognized_by_language_name() {
        assert!(is_mermaid("mermaid"));
        assert!(is_mermaid(" Mermaid "));
        assert!(is_mermaid("mmd"));

        assert!(!is_mermaid(""));
        assert!(!is_mermaid("rust"));
        assert!(!is_mermaid("mermaid-js"));
    }

    #[test]
    fn diagrams_are_laid_out_in_the_interface_palette_and_font() {
        let layout = layout(&request(
            "sequenceDiagram\n  User->>Halfstep: Send\n  Halfstep-->>User: Reply",
            480.,
        ))
        .expect("sequence diagram lays out");

        assert_eq!(layout.kind, "sequence");
        assert!(layout.svg.starts_with("<svg font-family=\"Helvetica\" "));
        assert!(layout.svg.contains("#f0f2f4"), "foreground colour is used");
        assert!(
            !layout.svg.contains("var("),
            "usvg cannot resolve CSS variables"
        );
        assert!(layout.width > 0. && layout.height > 0.);
    }

    #[test]
    fn wide_flowcharts_turn_downward_to_fit_the_panel() {
        let source = "flowchart LR\n  Client --> Balancer --> API --> Queue --> Workers --> Store --> Archive";
        let narrow = layout(&request(source, 320.)).expect("narrow layout");
        let wide = layout(&request(source, 2000.)).expect("wide layout");

        assert!(narrow.width <= 320., "narrow width {}", narrow.width);
        assert!(narrow.height > narrow.width);
        assert!(wide.width > wide.height);
    }

    #[test]
    fn drawings_rasterize_at_display_density_within_the_available_width() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let source = "flowchart TD\n  A[Question] --> B{Clear?}\n  B -->|Yes| C[Answer]";
        let drawn = draw(&request(source, 480.), &renderer).expect("flowchart draws");
        let pixels = drawn.image.size(0);

        assert_eq!(drawn.kind, "flowchart");
        assert!(drawn.width <= px(480.));
        assert_eq!(pixels.width.0, (f32::from(drawn.width) * 2.).round() as i32);
        assert!((pixels.height.0 - (f32::from(drawn.height) * 2.).round() as i32).abs() <= 1);
    }

    #[gpui::test]
    fn expand_follows_the_visible_drawing_during_redraws(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{VisualTestContext, component::WindowExt};

        const ORIGINAL: &str = "flowchart TD\n  A --> B";

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });

        for (next, opens) in [
            (ORIGINAL, true),
            ("flowchart TD\n  A --> B\n  B -->", true),
            ("flowchart TD\n  A --> B\n  B --> C", false),
            ("not a diagram", false),
        ] {
            for click_first in [true, false] {
                let (window, diagram) = crate::test_support::open_window(cx, None, |window, cx| {
                    DiagramView::new(ORIGINAL, Arc::new(|_| {}), window, cx)
                });
                let mut panel = VisualTestContext::from_window(window, cx);

                panel.update(|window, cx| {
                    diagram.update(cx, |view, cx| {
                        let initial = request(ORIGINAL, 480.);
                        let drawn = draw(&initial, &cx.svg_renderer()).expect("initial diagram");
                        view.finish(initial, Ok(drawn), window, cx);

                        if click_first {
                            view.expand(window, cx);
                        }

                        view.sync(next, window, cx);
                        if !click_first {
                            view.expand(window, cx);
                        }

                        let redraw = view.requested.clone().expect("pending redraw");
                        let result = draw(&redraw, &cx.svg_renderer());
                        view.finish(redraw, result, window, cx);
                    });
                });
                panel.run_until_parked();

                panel.update(|window, cx| {
                    assert_eq!(
                        window.has_active_dialog(cx),
                        opens,
                        "{next:?}, click first: {click_first}"
                    );
                });
            }
        }
    }

    #[test]
    fn previews_show_the_drawing_at_full_size_within_the_pixel_limits() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let messages = (0..12)
            .map(|index| format!("  Service{index}->>Service{}: Request {index}", index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let source = format!("sequenceDiagram\n{messages}");
        let drawn = draw(&request(&source, 480.), &renderer).expect("sequence diagram draws");
        let preview = preview_size(drawn.natural, 2.);

        assert!(
            drawn.natural.width > 480.,
            "a long sequence cannot turn downward, so inline shrinks it: {:?}",
            drawn.natural
        );
        assert!(drawn.width <= px(480.));
        assert_eq!(
            preview.width.0,
            (drawn.natural.width * 2.).round() as i32,
            "the preview's 100% is the drawing's full size"
        );

        let tall = preview_size(size(500., 20_000.), 2.);
        let huge = preview_size(size(6_000., 6_000.), 2.);

        assert!(tall.height.0 as f32 <= PREVIEW_SIDE_LIMIT);
        assert!((huge.width.0 as f32 * huge.height.0 as f32) <= PREVIEW_PIXEL_LIMIT * 1.001);
        assert!(
            ((tall.width.0 as f32 / tall.height.0 as f32) - 500. / 20_000.).abs() < 0.001,
            "limits scale both sides alike"
        );
    }

    #[test]
    fn node_and_participant_labels_scale_with_text_size() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let cases = [
            ("flowchart node", "flowchart LR\n  A[Draft]"),
            (
                "sequence participant",
                "sequenceDiagram\n  participant Alice",
            ),
        ];

        for (label, source) in cases {
            let mut request = request(source, 2000.);
            let small = draw(&request, &renderer).expect("14pt diagram draws");

            request.font_size = 32.;
            let large = draw(&request, &renderer).expect("32pt diagram draws");
            let small_ink = first_ink_band_height(&small.image);
            let large_ink = first_ink_band_height(&large.image);

            assert!(small_ink > 0, "missing {label} at 14pt");
            assert!(
                large_ink >= 2 * small_ink,
                "{label} did not scale: 14pt={small_ink}px, 32pt={large_ink}px"
            );

            request.max_width = large.natural.width / 2.;
            let fitted = draw(&request, &renderer).expect("fitted diagram draws");
            let size = preview_size(fitted.natural, request.scale_factor);
            let preview = rasterize(&fitted.svg, size, &renderer).expect("preview draws");

            assert!(fitted.width <= px(request.max_width));
            assert!((1..large_ink).contains(&first_ink_band_height(&fitted.image)));
            assert_eq!(first_ink_band_height(&preview), large_ink, "{label}");
        }
    }

    #[test]
    fn architecture_labels_keep_their_configured_size_in_a_large_reply() {
        let renderer = SvgRenderer::new(Arc::new(()));
        let source = "architecture-beta\n  service db(database)[Database]";
        let configured = format!("---\nconfig:\n  architecture:\n    fontSize: 12\n---\n{source}");
        let mut normal = request(source, 480.);
        normal.font_size = 12.;
        let mut large = request(&configured, 480.);
        large.font_size = 32.;

        let expected = draw(&normal, &renderer).expect("12pt service label");
        let actual = draw(&large, &renderer).expect("12pt service label in a 32pt reply");

        assert_eq!(actual.natural, expected.natural);
        assert_eq!(actual.image.size(0), expected.image.size(0));
        assert!(
            actual.image.as_bytes(0).expect("configured frame")
                == expected.image.as_bytes(0).expect("reference frame"),
            "the service label should match the size used for layout"
        );
    }

    #[test]
    fn invalid_sources_report_a_readable_error() {
        let error = layout(&request("flowchart TD\n  A --> ", 480.))
            .expect_err("an edge without a target is a syntax error");
        let message = error.to_string();

        assert!(!message.is_empty());
        assert!(layout(&request("not a diagram", 480.)).is_err());
    }

    #[test]
    fn hostile_sources_are_bounded_rather_than_drawn() {
        let fan = (0..40)
            .map(|index| format!("N{index}"))
            .collect::<Vec<_>>()
            .join(" & ");
        let source = format!("flowchart TD\n  {fan} --> {fan}");

        assert!(
            layout(&request(&source, 480.)).is_err(),
            "1,600 edges exceed the limit"
        );
    }
}
