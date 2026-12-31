use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use gpui_kit::component::{
    ActiveTheme, Icon, Selectable, Sizable, Size,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Editor, EditorState},
    marker::{Marker, MarkerContent, MarkerLoadingStyle},
    text::{MarkdownNode, MarkdownParseContext, MarkdownPlugin, markdown_ast},
    v_flex,
};
use gpui_kit::{
    App, Context, Entity, IntoElement, Render, Transformation, Window, assets, base::spring, div,
    prelude::*, px, size,
};

use crate::{appearance::UiMetrics, tooltips::tooltip, ui_kit};

mod diagram;
mod reply_ui;

use diagram::DiagramView;
pub(crate) use diagram::is_mermaid;
use reply_ui::ReplyUi;
pub(crate) use reply_ui::is_reply_ui;

const NODE_NAME: &str = "halfstep-code";

type ResizeCallback = Arc<dyn Fn(&mut App) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct CodeBlocks {
    views: Arc<Mutex<HashMap<usize, Entity<CodeBlockView>>>>,
    on_resize: ResizeCallback,
}

impl CodeBlocks {
    pub fn new(on_resize: impl Fn(&mut App) + Send + Sync + 'static) -> Self {
        Self {
            views: Arc::default(),
            on_resize: Arc::new(on_resize),
        }
    }

    /// Forgets the views of blocks that no longer start where they did, once `text`
    /// replaced the message's text instead of extending it. Views are kept by where
    /// their block starts, so a block that moved gets a new one.
    pub fn retain_in(&self, text: &str) {
        self.views
            .lock()
            .expect("code block view map lock poisoned")
            .retain(|start, _| starts_code(text, *start));
    }
}

/// Whether a code block can start at byte `start` of `text`: a fence, or the
/// indentation of an indented block.
fn starts_code(text: &str, start: usize) -> bool {
    text.get(start..).is_some_and(|rest| {
        rest.starts_with("```") || rest.starts_with("~~~") || rest.starts_with([' ', '\t'])
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodeContent {
    source_start: usize,
    language: String,
    code: String,
}

impl MarkdownPlugin for CodeBlocks {
    fn name(&self) -> &str {
        NODE_NAME
    }

    fn is_block(&self) -> bool {
        true
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        parse_code(node, cx.source(), cx.offset())
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(content) = node.data::<CodeContent>() else {
            return div().child(node.as_text().to_owned()).into_any_element();
        };
        let view = {
            let mut views = self
                .views
                .lock()
                .expect("code block view map lock poisoned");
            views
                .entry(content.source_start)
                .or_insert_with(|| {
                    cx.new(|cx| CodeBlockView::new(content, self.on_resize.clone(), window, cx))
                })
                .clone()
        };
        view.update(cx, |view, cx| view.sync(content, window, cx));

        view.into_any_element()
    }
}

fn parse_code(node: &markdown_ast::Node, source: &str, offset: usize) -> Option<MarkdownNode> {
    let markdown_ast::Node::Code(code) = node else {
        return None;
    };
    let position = code.position.as_ref()?;
    let source = source.get(position.start.offset..position.end.offset)?;
    let content = CodeContent {
        source_start: offset + position.start.offset,
        language: code.lang.clone().unwrap_or_default(),
        code: code.value.clone(),
    };

    Some(
        MarkdownNode::new(NODE_NAME, content)
            .text(code.value.clone())
            .markdown(source.to_owned()),
    )
}

struct CodeBlockView {
    content: CodeContent,
    editor: Entity<EditorState>,
    wrapped: bool,
    wrap_hovered: bool,
    measured_rows: usize,
    on_resize: ResizeCallback,
    /// The drawing of a Mermaid fence, shown in place of its source.
    diagram: Option<Entity<DiagramView>>,
    /// The view a valid `ui` fence describes, shown in place of its source.
    reply_ui: Option<ReplyUi>,
    show_source: bool,
    source_hovered: bool,
    expand_hovered: bool,
}

impl CodeBlockView {
    fn new(
        content: &CodeContent,
        on_resize: ResizeCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language(content.language.clone())
                .line_number(false)
                .folding(false)
                .searchable(false)
                .soft_wrap(true)
                .scroll_bounce(false)
                .scroll_beyond_last_line(Some(0));
            editor.set_value(content.code.clone(), window, cx);

            editor
        });
        cx.observe(&editor, |this, editor, cx| {
            let rows = editor.read(cx).display_map().wrap_row_count();
            if rows != this.measured_rows {
                this.measured_rows = rows;
                (this.on_resize)(cx);
                cx.notify();
            }
        })
        .detach();

        Self {
            content: content.clone(),
            editor,
            wrapped: true,
            wrap_hovered: false,
            measured_rows: 0,
            on_resize,
            diagram: None,
            reply_ui: reply_ui::parse(&content.language, &content.code),
            show_source: false,
            source_hovered: false,
            expand_hovered: false,
        }
    }

    fn sync(&mut self, content: &CodeContent, window: &mut Window, cx: &mut Context<Self>) {
        // Synced on every frame: the drawing also follows theme, width and density.
        let mut preview_changed = false;
        if !is_mermaid(&content.language) {
            preview_changed = self.diagram.take().is_some();
        } else if self.diagram.is_none() {
            let on_resize = self.on_resize.clone();
            self.diagram =
                Some(cx.new(|cx| DiagramView::new(&content.code, on_resize, window, cx)));
        }
        if let Some(diagram) = &self.diagram {
            diagram.update(cx, |diagram, cx| diagram.sync(&content.code, window, cx));
        }
        if self.content == *content {
            return;
        }

        let reply_ui = reply_ui::parse(&content.language, &content.code);
        preview_changed |= self.reply_ui != reply_ui;
        self.reply_ui = reply_ui;
        if preview_changed {
            let on_resize = self.on_resize.clone();
            cx.defer(move |cx| on_resize(cx));
        }

        self.editor.update(cx, |editor, cx| {
            let selection = editor.selected_range();
            let scroll = editor.scroll_offset();
            if editor.language_name().as_ref() != content.language {
                editor.set_highlighter(content.language.clone(), cx);
            }
            // Appending keeps the editor's syntax parser incremental during streaming.
            if let Some(suffix) = content.code.strip_prefix(&self.content.code) {
                if !suffix.is_empty() {
                    let end = self.content.code.len();
                    editor.set_selected_range(end..end, cx);
                    editor.insert(suffix.to_owned(), window, cx);
                }
            } else {
                editor.set_value(content.code.clone(), window, cx);
            }
            editor.set_selected_range(selection, cx);
            editor.set_scroll_offset(scroll, cx);
        });
        self.content = content.clone();
        cx.notify();
    }
}

impl Render for CodeBlockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        let motion = cx.theme().motion_tokens().spring_control;
        let wrap_target = if self.wrap_hovered { 1.08 } else { 1. };
        let wrap_scale = spring("wrap-icon-scale", wrap_target, motion, window, cx);
        let rows = self.editor.read(cx).display_map().wrap_row_count().max(1);
        // The editor can re-wrap while painting without notifying (after Wrap is
        // toggled, or the width changes), so the transcript would keep this row's old
        // height; report a changed row count once this render is done.
        if rows != self.measured_rows {
            self.measured_rows = rows;
            let on_resize = self.on_resize.clone();
            cx.defer(move |cx| on_resize(cx));
        }
        // Match Editor's rounded line height and its internal Small padding.
        let line_height = (cx.theme().mono_font_size * 1.5).round();
        let height = line_height * rows as f32 + Size::Small.input_py() * 2.;
        let action_size = ui_kit::icon_button_size(metrics);
        let glyph_size = ui_kit::icon_glyph_size(metrics);
        let diagram = self.diagram.as_ref().map(|diagram| diagram.read(cx));
        let drawn = diagram.is_some_and(DiagramView::is_drawn);
        let diagram_failure = diagram.and_then(DiagramView::failure).map(|failure| {
            if drawn {
                format!("Showing the last version that drew. {failure}")
            } else {
                format!("Diagram not drawn: {failure}")
            }
        });
        let diagram_shown = drawn && !self.show_source;
        let drawing = diagram.is_some() && !drawn && diagram_failure.is_none();
        let has_preview = drawn || self.reply_ui.is_some();
        let preview_shown = has_preview && !self.show_source;
        let source_scale = if has_preview {
            let source_target = if self.source_hovered { 1.08 } else { 1. };
            spring("source-icon-scale", source_target, motion, window, cx)
        } else {
            1.
        };
        let expand_scale = if diagram_shown {
            let expand_target = if self.expand_hovered { 1.08 } else { 1. };
            spring("expand-icon-scale", expand_target, motion, window, cx)
        } else {
            1.
        };
        let (source_label, source_icon) = if preview_shown {
            ("Show source", assets::IconName::FileText)
        } else if self.reply_ui.is_some() {
            ("Show preview", assets::IconName::LayoutDashboard)
        } else {
            ("Show diagram", assets::IconName::Network)
        };
        let language = if self.diagram.is_some() {
            "Mermaid"
        } else if let Some(reply_ui) = &self.reply_ui {
            reply_ui.name()
        } else if self.content.language.is_empty() {
            "Code"
        } else {
            &self.content.language
        };

        // Until its first drawing lands, a diagram is only the status the reply showed
        // while it streamed, so neither its source nor an empty frame flashes in.
        if drawing {
            return div()
                .debug_selector(|| "diagram-drawing".to_owned())
                .child(
                    Marker::new()
                        .id("diagram-drawing")
                        .role(gpui_kit::Role::Status)
                        .loading(true)
                        .with_loading_style(MarkerLoadingStyle::Shimmer)
                        .text_size(px(metrics.body_font_size))
                        .line_height(px(metrics.body_line_height))
                        .content(MarkerContent::new().text("Drawing a diagram…")),
                )
                .into_any_element();
        }

        v_flex()
            .w_full()
            .min_w_0()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted)
            .overflow_hidden()
            // As much room under the last line as above the header row.
            .pb(metrics.spacing(8.))
            .child(
                h_flex()
                    .h(action_size)
                    .w_full()
                    .mt(metrics.spacing(8.))
                    .px(metrics.spacing(8.))
                    .justify_between()
                    .gap(metrics.spacing(8.))
                    .child(
                        h_flex()
                            .debug_selector(|| "code-language".to_owned())
                            // Toward the top, not centered on the round buttons.
                            .self_start()
                            .pt(metrics.spacing(3.))
                            .min_w_0()
                            .gap(metrics.spacing(6.))
                            .text_xs()
                            .line_height(gpui_kit::relative(1.))
                            .text_color(cx.theme().muted_foreground)
                            .child(
                                Icon::new(if self.reply_ui.is_some() {
                                    assets::IconName::LayoutDashboard
                                } else {
                                    language_icon(&self.content.language, self.diagram.is_some())
                                })
                                .size(glyph_size)
                                .flex_shrink_0(),
                            )
                            .child(div().truncate().child(language.to_owned())),
                    )
                    .child(
                        h_flex()
                            .gap(metrics.spacing(2.))
                            .when(diagram_shown, |actions| {
                                actions.child(
                                    div().debug_selector(|| "diagram-expand".to_owned()).child(
                                        tooltip(
                                            "diagram-expand-hover",
                                            "Expand diagram",
                                            Button::new("diagram-expand")
                                                .ghost()
                                                .small()
                                                .w(action_size)
                                                .h(action_size)
                                                .icon(
                                                    Icon::new(assets::IconName::Maximize)
                                                        .size(glyph_size)
                                                        .transform(Transformation::scale(size(
                                                            expand_scale,
                                                            expand_scale,
                                                        ))),
                                                )
                                                .accessibility_id("code-block.expand-diagram")
                                                .accessibility_label("Expand diagram")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if let Some(diagram) = &this.diagram {
                                                        diagram.update(cx, |diagram, cx| {
                                                            diagram.expand(window, cx)
                                                        });
                                                    }
                                                })),
                                        )
                                        .on_hover(
                                            cx.listener(|this, hovered, _, cx| {
                                                this.expand_hovered = *hovered;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                                )
                            })
                            .when(has_preview, |actions| {
                                actions.child(
                                    div()
                                        .debug_selector(|| "code-block-source".to_owned())
                                        .child(
                                            tooltip(
                                                "diagram-source-hover",
                                                source_label,
                                                Button::new("diagram-source")
                                                    .ghost()
                                                    .small()
                                                    .w(action_size)
                                                    .h(action_size)
                                                    .icon(
                                                        Icon::new(source_icon)
                                                            .size(glyph_size)
                                                            .transform(Transformation::scale(
                                                                size(source_scale, source_scale),
                                                            )),
                                                    )
                                                    .accessibility_id("code-block.toggle-source")
                                                    .accessibility_label(source_label)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.show_source = !this.show_source;
                                                        (this.on_resize)(cx);
                                                        cx.notify();
                                                    })),
                                            )
                                            .on_hover(
                                                cx.listener(|this, hovered, _, cx| {
                                                    this.source_hovered = *hovered;
                                                    cx.notify();
                                                }),
                                            ),
                                        ),
                                )
                            })
                            .when(!preview_shown, |actions| {
                                actions.child(
                                    tooltip(
                                        "wrap-code-hover",
                                        if self.wrapped {
                                            "Disable code wrapping"
                                        } else {
                                            "Wrap code lines"
                                        },
                                        Button::new("wrap-code")
                                            .ghost()
                                            .small()
                                            .w(action_size)
                                            .h(action_size)
                                            .icon(
                                                Icon::new(assets::IconName::TextWrap)
                                                    .size(glyph_size)
                                                    .transform(Transformation::scale(size(
                                                        wrap_scale, wrap_scale,
                                                    ))),
                                            )
                                            .selected(self.wrapped)
                                            .toggled(self.wrapped)
                                            .accessibility_id("code-block.wrap")
                                            .accessibility_label(if self.wrapped {
                                                "Disable code wrapping"
                                            } else {
                                                "Wrap code lines"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.wrapped = !this.wrapped;
                                                this.editor.update(cx, |editor, cx| {
                                                    editor.set_soft_wrap(this.wrapped, window, cx)
                                                });
                                                (this.on_resize)(cx);
                                                cx.notify();
                                            })),
                                    )
                                    .on_hover(cx.listener(
                                        |this, hovered, _, cx| {
                                            this.wrap_hovered = *hovered;
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .child({
                                let view = cx.weak_entity();

                                ui_kit::copy_button("copy-code", "Copy code", "Copied", move |cx| {
                                    view.upgrade()
                                        .map(|view| view.read(cx).content.code.clone())
                                        .unwrap_or_default()
                                })
                            }),
                    ),
            )
            .when_some(diagram_failure, |block, failure| {
                block.child(
                    div()
                        .px(metrics.spacing(8.))
                        .pt(metrics.spacing(4.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(failure),
                )
            })
            .map(|block| match (&self.diagram, &self.reply_ui) {
                (Some(diagram), _) if diagram_shown => block.child(diagram.clone()),
                (_, Some(reply_ui)) if preview_shown => block.child(reply_ui.render(cx)),
                _ => block.child(
                    div()
                        .relative()
                        .child(
                            Editor::new(&self.editor)
                                .readonly(true)
                                .appearance(false)
                                .bordered(false)
                                .small()
                                .h(height)
                                .px(metrics.spacing(8.))
                                .py_0()
                                .accessibility_id("code-block.editor")
                                .aria_label("Code block"),
                        )
                        // Unwrapped lines run past the card's edge and fade out
                        // there instead of stopping at a hard cut; the fade takes
                        // no clicks, so the code still scrolls and selects under it.
                        .when(!self.wrapped, |code| {
                            let edge = cx.theme().muted;

                            code.child(
                                div()
                                    .debug_selector(|| "code-fade".to_owned())
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .right_0()
                                    .w(metrics.spacing(32.))
                                    .bg(gpui_kit::linear_gradient(
                                        90.,
                                        gpui_kit::linear_color_stop(edge.opacity(0.), 0.),
                                        gpui_kit::linear_color_stop(edge, 1.),
                                    )),
                            )
                        }),
                ),
            })
            .into_any_element()
    }
}

/// The icon beside a code card's language: a terminal for shell, the diagram
/// glyph for Mermaid, a code file for everything else.
fn language_icon(language: &str, diagram: bool) -> assets::IconName {
    const SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "shell", "console", "terminal"];

    if diagram {
        assets::IconName::Network
    } else if SHELLS.contains(&language.to_ascii_lowercase().as_str()) {
        assets::IconName::SquareTerminal
    } else {
        assets::IconName::FileCode
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Appearance;
    use gpui_kit::component::WindowExt;
    use gpui_kit::{
        AnyWindowHandle, AppContext, InputEvent, Modifiers, Pixels, ScrollDelta, ScrollEvent,
        TestAppContext, VisualTestContext, point, px,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn only_views_whose_block_still_starts_in_place_are_kept() {
        let text = "Intro\n\n```rust\nfn main() {}\n```\n\n    indented\n";

        assert!(starts_code(text, 7), "a fence");
        assert!(starts_code(text, 33), "an indented block");
        assert!(!starts_code(text, 0), "prose");
        assert!(!starts_code(text, text.len() + 1), "past the end");
    }

    struct CodeBlockHarness {
        block: Entity<CodeBlockView>,
        width: Pixels,
        vertical_scrolls: usize,
    }

    impl Render for CodeBlockHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("code-block-parent")
                .w(self.width)
                .on_scroll(cx.listener(|this, event: &ScrollEvent, _, _| {
                    if event.delta.pixel_delta(px(1.)).y != px(0.) {
                        this.vertical_scrolls += 1;
                    }
                }))
                .child(self.block.clone())
        }
    }

    fn rendered_block(
        cx: &mut TestAppContext,
        code: &str,
    ) -> (AnyWindowHandle, Entity<CodeBlockHarness>, Arc<AtomicUsize>) {
        let resizes = Arc::new(AtomicUsize::new(0));
        let resize_count = resizes.clone();
        let content = CodeContent {
            source_start: 0,
            language: "rust".to_owned(),
            code: code.to_owned(),
        };
        crate::test_support::init(cx);
        let (window, harness) =
            crate::test_support::open_window(cx, Some(size(px(400.), px(1400.))), |window, cx| {
                CodeBlockHarness {
                    block: cx.new(|cx| {
                        CodeBlockView::new(
                            &content,
                            Arc::new(move |_| {
                                resize_count.fetch_add(1, Ordering::Relaxed);
                            }),
                            window,
                            cx,
                        )
                    }),
                    width: px(360.),
                    vertical_scrolls: 0,
                }
            });
        settle_layout(cx, window);

        (window, harness, resizes)
    }

    fn settle_layout(cx: &mut TestAppContext, handle: AnyWindowHandle) {
        // Wrapping is measured in layout; its notification then updates block height.
        for _ in 0..4 {
            cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx))
                .expect("render code-block layout");
        }
    }

    fn editor(cx: &TestAppContext, harness: &Entity<CodeBlockHarness>) -> Entity<EditorState> {
        cx.update(|cx| harness.read(cx).block.read(cx).editor.clone())
    }

    fn try_scroll_to_bottom(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        editor: &Entity<EditorState>,
    ) {
        cx.update(|cx| {
            editor.update(cx, |editor, cx| {
                editor.set_scroll_offset(point(px(0.), px(-10000.)), cx);
            })
        });
        settle_layout(cx, window);
    }

    #[gpui::test]
    fn short_code_does_not_scroll_and_passes_the_wheel_to_the_conversation(
        cx: &mut TestAppContext,
    ) {
        let (window, harness, _) = rendered_block(cx, "fn main() {\n    println!(\"hello\");\n}");
        let editor = editor(cx, &harness);

        try_scroll_to_bottom(cx, window, &editor);

        cx.update(|cx| {
            let editor = editor.read(cx);
            assert_eq!(
                editor.scroll_offset().y,
                px(0.),
                "bounds={:?}, line_height={:?}, rows={}, mono={:?}",
                editor.input_bounds(),
                editor.line_height(),
                editor.display_map().wrap_row_count(),
                cx.theme().mono_font_size
            );
        });

        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                ScrollEvent {
                    position: editor.read(cx).input_bounds().center(),
                    delta: ScrollDelta::Lines(point(0., -3.)),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
        })
        .expect("scroll over the code block");

        cx.update(|cx| {
            assert_eq!(
                harness.read(cx).vertical_scrolls,
                1,
                "vertical wheel input must reach the surrounding conversation"
            )
        });
    }

    #[gpui::test]
    fn full_code_height_tracks_wrapping_and_unwrapped_code_scrolls_only_horizontally(
        cx: &mut TestAppContext,
    ) {
        let code = format!("let source = \"{}\";", "word ".repeat(160));
        let (window, harness, resizes) = rendered_block(cx, &code);
        let editor = editor(cx, &harness);
        let wide_rows = cx.update(|cx| editor.read(cx).display_map().wrap_row_count());
        let previous_resizes = resizes.load(Ordering::Relaxed);

        cx.update(|cx| {
            harness.update(cx, |harness, cx| {
                harness.width = px(180.);
                cx.notify();
            })
        });
        settle_layout(cx, window);
        try_scroll_to_bottom(cx, window, &editor);

        cx.update(|cx| {
            let editor = editor.read(cx);
            let rows = editor.display_map().wrap_row_count();
            let line_height = editor.line_height().expect("editor has laid out");

            assert!(rows > wide_rows);
            assert!(rows > 16, "fixture must exceed the old height cap");
            assert!(
                editor.input_bounds().size.height >= line_height * rows as f32,
                "bounds={:?}, line_height={line_height:?}, rows={rows}, mono={:?}",
                editor.input_bounds(),
                cx.theme().mono_font_size
            );
            assert_eq!(editor.scroll_offset().y, px(0.));
        });
        assert!(resizes.load(Ordering::Relaxed) > previous_resizes);

        cx.update_window(window, |_, window, cx| {
            let block = harness.read(cx).block.clone();
            block.update(cx, |block, cx| {
                block.wrapped = false;
                block
                    .editor
                    .update(cx, |editor, cx| editor.set_soft_wrap(false, window, cx));
                cx.notify();
            });
        })
        .expect("disable wrapping");
        settle_layout(cx, window);
        cx.update(|cx| {
            editor.update(cx, |editor, cx| {
                editor.set_scroll_offset(point(px(-10000.), px(-10000.)), cx);
            })
        });
        settle_layout(cx, window);

        cx.update(|cx| {
            let editor = editor.read(cx);

            assert_eq!(editor.display_map().wrap_row_count(), 1);
            assert_eq!(editor.scroll_offset().y, px(0.));
            assert!(editor.scroll_offset().x < px(0.));
        });
    }

    #[gpui::test]
    fn unwrapping_shrinks_the_block_to_one_row_per_line(cx: &mut TestAppContext) {
        let long = format!("  \"definition\": \"{}\",", "markup ".repeat(30));
        let code = format!("{{\n  \"id\": \"SGML\",\n{long}\n  \"see\": \"markup\"\n}}");
        let (window, harness, _) = rendered_block(cx, &code);
        let editor = editor(cx, &harness);
        cx.update(|cx| {
            harness.update(cx, |harness, cx| {
                harness.width = px(220.);
                cx.notify();
            })
        });
        settle_layout(cx, window);
        let wrapped_rows = cx.update(|cx| editor.read(cx).display_map().wrap_row_count());
        assert!(wrapped_rows > 5, "the long line wraps at this width");

        cx.update_window(window, |_, window, cx| {
            let block = harness.read(cx).block.clone();
            block.update(cx, |block, cx| {
                block.wrapped = false;
                block
                    .editor
                    .update(cx, |editor, cx| editor.set_soft_wrap(false, window, cx));
                cx.notify();
            });
        })
        .expect("disable wrapping");
        settle_layout(cx, window);

        cx.update(|cx| {
            let editor = editor.read(cx);
            let line_height = editor.line_height().expect("editor has laid out");

            assert_eq!(editor.display_map().wrap_row_count(), 5);
            assert!(
                editor.input_bounds().size.height < line_height * 6.,
                "the block is five rows tall, not the wrapped height: {:?}",
                editor.input_bounds()
            );
            assert_eq!(editor.scroll_offset().y, px(0.));
        });
    }

    /// A fence block whose drawing has not run yet.
    fn opened_fence(
        cx: &mut TestAppContext,
        language: &str,
        code: &str,
    ) -> (AnyWindowHandle, Entity<CodeBlockHarness>) {
        let content = CodeContent {
            source_start: 0,
            language: language.to_owned(),
            code: code.to_owned(),
        };
        crate::test_support::init(cx);
        let (window, harness) =
            crate::test_support::open_window(cx, Some(size(px(480.), px(1400.))), |window, cx| {
                let block = cx.new(|cx| {
                    let mut block = CodeBlockView::new(&content, Arc::new(|_| {}), window, cx);
                    block.sync(&content, window, cx);
                    block
                });

                CodeBlockHarness {
                    block,
                    width: px(440.),
                    vertical_scrolls: 0,
                }
            });

        (window, harness)
    }

    fn rendered_fence(
        cx: &mut TestAppContext,
        language: &str,
        code: &str,
    ) -> (AnyWindowHandle, Entity<CodeBlockHarness>) {
        let (window, harness) = opened_fence(cx, language, code);
        settle_drawing(cx, window);

        (window, harness)
    }

    fn settle_drawing(cx: &mut TestAppContext, window: AnyWindowHandle) {
        // Redraws and error notices wait on timers; let them fire.
        for _ in 0..3 {
            cx.executor().advance_clock(Duration::from_secs(2));
            cx.run_until_parked();
            settle_layout(cx, window);
        }
    }

    #[gpui::test]
    fn mermaid_fences_show_a_drawing_with_a_source_toggle(cx: &mut TestAppContext) {
        let (window, harness) = rendered_fence(
            cx,
            "mermaid",
            "sequenceDiagram\n  User->>Halfstep: Send\n  Halfstep-->>User: Reply",
        );
        let block = cx.update(|cx| harness.read(cx).block.clone());

        cx.update(|cx| {
            let block = block.read(cx);
            let diagram = block.diagram.as_ref().expect("Mermaid fence has a diagram");

            assert!(diagram.read(cx).is_drawn());
            assert!(!block.show_source);
        });

        cx.update(|cx| {
            block.update(cx, |block, cx| {
                block.show_source = true;
                cx.notify();
            })
        });
        settle_layout(cx, window);

        cx.update(|cx| {
            let rows = block
                .read(cx)
                .editor
                .read(cx)
                .display_map()
                .wrap_row_count();

            assert_eq!(rows, 3, "the source view shows the fence text");
        });
    }

    #[gpui::test]
    fn a_diagram_shows_a_status_instead_of_its_source_until_it_is_drawn(cx: &mut TestAppContext) {
        let source = "flowchart TD\n  A --> B";
        let (window, _) = opened_fence(cx, "mermaid", source);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        window_cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(window_cx.debug_bounds("diagram-drawing").is_some());
        assert!(window_cx.debug_bounds("diagram-image").is_none());

        settle_drawing(cx, window);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        window_cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(window_cx.debug_bounds("diagram-drawing").is_none());
        assert!(window_cx.debug_bounds("diagram-image").is_some());
    }

    #[gpui::test]
    fn expanding_a_diagram_opens_its_full_size_drawing_in_the_preview(cx: &mut TestAppContext) {
        let messages = (0..12)
            .map(|index| format!("  Service{index}->>Service{}: Request {index}", index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let (window, _) = rendered_fence(cx, "mermaid", &format!("sequenceDiagram\n{messages}"));
        let mut cx = VisualTestContext::from_window(window, cx);
        let image = cx
            .debug_bounds("diagram-image")
            .expect("inline diagram bounds");

        cx.simulate_click(image.center(), Modifiers::default());
        cx.run_until_parked();
        settle_layout(&mut cx, window);

        cx.update(|window, cx| assert!(window.has_active_dialog(cx), "a click opens the preview"));
        let preview = cx
            .debug_bounds("image-preview-viewport")
            .expect("preview image area");
        assert!(
            preview.size.width >= image.size.width,
            "the preview is at least as large as the inline drawing: {preview:?} vs {image:?}"
        );

        cx.simulate_keystrokes("escape");
        settle_layout(&mut cx, window);
        cx.update(|window, cx| assert!(!window.has_active_dialog(cx)));

        let expand = cx
            .debug_bounds("diagram-expand")
            .expect("Expand button bounds")
            .center();
        cx.simulate_click(expand, Modifiers::default());
        cx.run_until_parked();
        settle_layout(&mut cx, window);

        cx.update(|window, cx| assert!(window.has_active_dialog(cx), "Expand opens the preview"));
    }

    fn fail_preview(
        cx: &mut VisualTestContext,
        window: AnyWindowHandle,
        harness: &Entity<CodeBlockHarness>,
    ) -> (Entity<DiagramView>, Arc<str>) {
        let diagram = cx.update(|_, cx| {
            let block = harness.read(cx).block.read(cx);

            block.diagram.clone().expect("diagram")
        });
        let expand = cx.debug_bounds("diagram-expand").expect("Expand").center();
        let valid = cx.update(|_, cx| {
            diagram.update(cx, |view, _| view.replace_preview_svg(Arc::from("<svg>")))
        });

        cx.simulate_click(expand, Modifiers::default());
        cx.run_until_parked();
        settle_layout(cx, window);
        cx.update(|window, cx| assert!(!window.has_active_dialog(cx)));
        assert!(cx.debug_bounds("diagram-expand-failure").is_some());

        (diagram, valid)
    }

    #[gpui::test]
    fn a_failed_preview_keeps_the_drawing_and_allows_retry(cx: &mut TestAppContext) {
        let (window, harness) = rendered_fence(cx, "mermaid", "flowchart TD\n  A --> B");
        let mut cx = VisualTestContext::from_window(window, cx);
        let (diagram, valid) = fail_preview(&mut cx, window, &harness);

        let notice = cx
            .debug_bounds("diagram-expand-failure")
            .expect("retry guidance");
        let image = cx
            .debug_bounds("diagram-image")
            .expect("still drawn inline");
        assert!(notice.size.height > px(0.) && notice.bottom() <= image.top());

        cx.update(|_, cx| diagram.update(cx, |view, _| view.replace_preview_svg(valid)));
        cx.simulate_click(image.center(), Modifiers::default());
        cx.run_until_parked();
        settle_layout(&mut cx, window);

        cx.update(|window, cx| assert!(window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        settle_layout(&mut cx, window);
        assert!(cx.debug_bounds("diagram-expand-failure").is_none());
        assert!(cx.debug_bounds("diagram-image").is_some());
    }

    #[gpui::test]
    fn redrawing_at_a_new_width_retires_the_previous_preview_failure(cx: &mut TestAppContext) {
        let (window, harness) = rendered_fence(cx, "mermaid", "flowchart TD\n  A --> B");
        let mut cx = VisualTestContext::from_window(window, cx);
        fail_preview(&mut cx, window, &harness);

        cx.update(|_, cx| {
            harness.update(cx, |harness, cx| {
                harness.width = px(320.);
                cx.notify();
            });
        });
        settle_drawing(&mut cx, window);

        assert!(cx.debug_bounds("diagram-expand-failure").is_none());
        let image = cx.debug_bounds("diagram-image").expect("redrawn diagram");
        cx.simulate_click(image.center(), Modifiers::default());
        cx.run_until_parked();
        settle_layout(&mut cx, window);
        cx.update(|window, cx| assert!(window.has_active_dialog(cx)));
    }

    #[gpui::test]
    fn invalid_mermaid_stays_readable_as_code_and_other_fences_are_not_drawn(
        cx: &mut TestAppContext,
    ) {
        let (_, invalid) = rendered_fence(cx, "mermaid", "flowchart TD\n  A -->");
        cx.update(|cx| {
            let block = invalid.read(cx).block.read(cx);
            let diagram = block.diagram.as_ref().expect("Mermaid fence has a diagram");

            assert!(!diagram.read(cx).is_drawn());
            assert!(
                diagram.read(cx).failure().is_some(),
                "the error is shown once the source settles"
            );
        });

        let (_, rust) = rendered_fence(cx, "rust", "let answer = 42;");
        cx.update(|cx| assert!(rust.read(cx).block.read(cx).diagram.is_none()));
    }

    /// The accessibility nodes of the window's last frame, as `(role, name)`.
    fn accessible_nodes(window_cx: &mut VisualTestContext) -> Vec<(String, String)> {
        window_cx.simulate_accessibility_activation();
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        let json = window_cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&json).expect("tree JSON");

        tree["nodes"]
            .as_object()
            .expect("tree nodes")
            .values()
            .map(|node| {
                let aria = &node["aria"];
                let name = aria["label"].as_str().or(aria["value"].as_str());

                (
                    aria["role"].as_str().unwrap_or_default().to_owned(),
                    name.unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    #[gpui::test]
    fn every_ui_fence_draws_its_values_natively_without_controls_of_its_own(
        cx: &mut TestAppContext,
    ) {
        for (name, source, expected) in reply_ui::FIXTURES {
            let (window, harness) = rendered_fence(cx, "ui", source);

            for (appearance, width) in [
                (Appearance::Light, 440.),
                (Appearance::Dark, 440.),
                (Appearance::Dark, 260.),
            ] {
                cx.update_window(window, |_, window, cx| {
                    crate::appearance::apply(appearance, window, cx);
                    harness.update(cx, |harness, cx| {
                        harness.width = px(width);
                        cx.notify();
                    });
                })
                .expect("restyle the window");
                settle_layout(cx, window);
                let mut window_cx = VisualTestContext::from_window(window, cx);
                let body = window_cx.debug_bounds("reply-ui").expect(name);
                let nodes = accessible_nodes(&mut window_cx);

                assert!(
                    body.size.height > px(30.) && body.size.width <= px(width),
                    "{name} at {width}: {body:?}"
                );
                for text in expected {
                    assert!(
                        nodes.iter().any(|(_, name)| name == text),
                        "{name} shows {text:?}: {nodes:?}"
                    );
                }
                let mut buttons = nodes
                    .iter()
                    .filter(|(role, _)| role == "Button")
                    .map(|(_, name)| name.as_str())
                    .collect::<Vec<_>>();
                buttons.sort_unstable();
                assert_eq!(buttons, ["Copy code", "Show source"], "{name}");
            }
        }
    }

    #[gpui::test]
    fn charts_are_named_and_have_room_to_draw(cx: &mut TestAppContext) {
        for (index, selector, role) in [
            (0, "reply-ui-bars", "Figure"),
            (1, "reply-ui-stacks", "Figure"),
            (2, "reply-ui-line", "Image"),
            (3, "reply-ui-pie", "Image"),
        ] {
            let (name, source, expected) = reply_ui::FIXTURES[index];
            let (window, _) = rendered_fence(cx, "ui", source);
            let mut window_cx = VisualTestContext::from_window(window, cx);
            let chart = window_cx.debug_bounds(selector).expect(name);
            let nodes = accessible_nodes(&mut window_cx);

            assert!(
                chart.size.width > px(100.) && chart.size.height > px(60.),
                "{name}: {chart:?}"
            );
            assert!(
                nodes.contains(&(role.to_owned(), format!("{name}: {}", expected[0]))),
                "{name}: {nodes:?}"
            );
        }
    }

    #[gpui::test]
    fn charts_keep_room_beside_long_labels_and_with_flat_data(cx: &mut TestAppContext) {
        let long = "An unusually long label ".repeat(4);
        let long = long.trim_end();
        let points = format!(
            r#"[{{"label":"{long}","value":-9007199254740991}},{{"label":"{long}","value":0.000000000001}}]"#
        );
        let zeros = r#"[{"label":"a","value":0},{"label":"b","value":0}]"#;

        for (kind, selector) in [("bar", "reply-ui-bars"), ("line", "reply-ui-line")] {
            for data in [points.as_str(), zeros] {
                let source = format!(r#"{{"type":"{kind}","data":{data}}}"#);
                let (window, harness) = rendered_fence(cx, "ui", &source);
                cx.update(|cx| {
                    harness.update(cx, |harness, cx| {
                        harness.width = px(400.);
                        cx.notify();
                    })
                });
                settle_layout(cx, window);
                let mut window_cx = VisualTestContext::from_window(window, cx);
                let body = window_cx.debug_bounds("reply-ui").expect("view");
                let chart = window_cx.debug_bounds(selector).expect("chart");

                assert!(chart.size.width > px(60.), "{source}: {chart:?}");
                assert!(chart.right() <= body.right(), "{source}: {chart:?}");
            }
        }

        let stacked =
            r#"{"type":"stacked_bar","series":["a"],"data":[{"label":"x","values":[0]}]}"#;
        let (window, _) = rendered_fence(cx, "ui", stacked);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        assert!(window_cx.debug_bounds("reply-ui").is_some());
        assert!(window_cx.debug_bounds("reply-ui-segment").is_none());
    }

    /// A view without its code card, whose rounded clip hides what is painted
    /// inside it from `painted_quads`.
    struct BareReplyUi(ReplyUi);

    impl Render for BareReplyUi {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0.render(cx)
        }
    }

    #[gpui::test]
    fn a_line_of_zeros_is_drawn_along_its_axis(cx: &mut TestAppContext) {
        let source = r#"{"type":"line","data":[{"label":"a","value":0},{"label":"b","value":0},{"label":"c","value":0}]}"#;
        let view = reply_ui::parse("ui", source).expect("a line of zeros is valid");
        crate::test_support::init(cx);
        let (window, _) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(400.))), |_, _| {
                BareReplyUi(view)
            });
        settle_layout(cx, window);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let points = window_cx.update(|window, _| {
            let dot = size(px(8.), px(8.)).scale(window.scale_factor());
            let mut points = window
                .painted_quads()
                .iter()
                .map(|quad| quad.bounds)
                .filter(|bounds| bounds.size == dot)
                .collect::<Vec<_>>();
            points.dedup();

            points.len()
        });

        assert_eq!(points, 3, "one dot per point");
    }

    #[gpui::test]
    fn wide_numbers_stay_whole_in_six_columns_at_the_narrowest_panel(cx: &mut TestAppContext) {
        let source = r#"{"type":"table","columns":["Country","This year","Last year","New","Rate","Next"],"rows":[["Spain",12500000,12000000,3,300,4]]}"#;
        let (window, harness) = rendered_fence(cx, "ui", source);
        cx.update_window(window, |_, window, cx| {
            crate::appearance::apply(Appearance::Light, window, cx);
            harness.update(cx, |harness, cx| {
                harness.width = px(408.);
                cx.notify();
            });
        })
        .expect("narrow the card");
        settle_layout(cx, window);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let mut bounds = |selector| window_cx.debug_bounds(selector).expect(selector);
        let table = bounds("reply-ui");
        let one_line = bounds("reply-ui-cell-1-5").size.height;

        for (header, cell) in [
            ("reply-ui-cell-0-0", "reply-ui-cell-1-0"),
            ("reply-ui-cell-0-1", "reply-ui-cell-1-1"),
            ("reply-ui-cell-0-2", "reply-ui-cell-1-2"),
            ("reply-ui-cell-0-3", "reply-ui-cell-1-3"),
            ("reply-ui-cell-0-4", "reply-ui-cell-1-4"),
            ("reply-ui-cell-0-5", "reply-ui-cell-1-5"),
        ] {
            let (header, cell) = (bounds(header), bounds(cell));

            assert_eq!(cell.size.height, one_line, "{cell:?}");
            assert_eq!(cell.left(), header.left());
            assert_eq!(cell.right(), header.right());
            assert!(cell.right() <= table.right(), "{cell:?} in {table:?}");
        }
    }

    #[gpui::test]
    fn bars_share_a_zero_line_below_labels_that_wrap_in_full(cx: &mut TestAppContext) {
        let long = "An unusually long label ".repeat(5);
        let long = long.trim_end();
        let source = format!(
            r#"{{"type":"bar","data":[{{"label":"Up","value":30}},{{"label":"{long}","value":-10}},{{"label":"Flat","value":0}},{{"label":"{long}","value":0.0000000000012345678901234567}}]}}"#
        );
        let (window, harness) = rendered_fence(cx, "ui", &source);

        for width in [260., 440.] {
            cx.update(|cx| {
                harness.update(cx, |harness, cx| {
                    harness.width = px(width);
                    cx.notify();
                })
            });
            settle_layout(cx, window);
            let mut window_cx = VisualTestContext::from_window(window, cx);
            let mut bounds = |selector| window_cx.debug_bounds(selector);
            let chart = bounds("reply-ui-bars").expect("chart");
            let up = bounds("reply-ui-bar-0").expect("positive bar");
            let down = bounds("reply-ui-bar-1").expect("negative bar");
            let line = bounds("reply-ui-bar-text-0").expect("short label");
            let wrapped = bounds("reply-ui-bar-text-1").expect("long label");
            let wide_value = bounds("reply-ui-bar-text-3").expect("long label and value");
            let near = |a: Pixels, b: Pixels| (a - b).abs() <= px(1.);

            assert!(bounds("reply-ui-bar-2").is_none(), "zero has no bar");
            assert!(near(down.right(), up.left()), "{down:?} meets {up:?}");
            assert!(near(down.left(), chart.left()), "{down:?} in {chart:?}");
            assert!(near(up.right(), chart.right()), "{up:?} in {chart:?}");
            assert!(
                near(up.size.width, chart.size.width * 0.75),
                "{up:?} in {chart:?}"
            );

            assert!(
                wrapped.size.height >= line.size.height * 3.,
                "every line of the label has room at {width}: {wrapped:?}"
            );
            assert!(wrapped.bottom() <= down.top(), "{wrapped:?} over {down:?}");
            assert!(
                wide_value.size.height <= wrapped.size.height + line.size.height * 2.,
                "a wide value leaves the label its width at {width}: {wide_value:?}"
            );
        }
    }

    #[gpui::test]
    fn invalid_ui_fences_stay_code_blocks(cx: &mut TestAppContext) {
        let source = r#"{"type":"table","columns":["a","b"],"rows":[["1"]]}"#;
        let (window, _) = rendered_fence(cx, "ui", source);
        let mut window_cx = VisualTestContext::from_window(window, cx);

        assert!(window_cx.debug_bounds("reply-ui").is_none());
        let nodes = accessible_nodes(&mut window_cx);
        let named = |name: &str| nodes.iter().any(|(_, node)| node == name);

        assert!(named("Code block") && named("Copy code") && named("Disable code wrapping"));
        assert!(!named("Show source") && !named("Show preview"));
    }

    #[gpui::test]
    fn a_ui_fence_switches_between_its_view_and_its_source(cx: &mut TestAppContext) {
        let (_, source, _) = reply_ui::FIXTURES[0];
        let (window, _) = rendered_fence(cx, "ui", source);
        let mut window_cx = VisualTestContext::from_window(window, cx);

        for (label, view_shown) in [("Show source", true), ("Show preview", false)] {
            assert_eq!(
                window_cx.debug_bounds("reply-ui").is_some(),
                view_shown,
                "{label}"
            );
            let names = accessible_nodes(&mut window_cx)
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>();
            let named = |name: &str| names.iter().any(|node| node == name);
            assert!(named(label) && named("Copy code"), "{names:?}");
            assert_eq!(named("Disable code wrapping"), !view_shown);
            assert!(!named("Expand diagram"));

            let toggle = window_cx
                .debug_bounds("code-block-source")
                .expect("source toggle bounds");
            window_cx.simulate_click(toggle.center(), Modifiers::default());
            window_cx.run_until_parked();
            settle_layout(&mut window_cx, window);
        }

        assert!(
            window_cx.debug_bounds("reply-ui").is_some(),
            "the view is back"
        );
    }

    #[gpui::test]
    fn replacing_a_block_in_place_never_leaves_an_earlier_preview(cx: &mut TestAppContext) {
        let resizes = Arc::new(AtomicUsize::new(0));
        let resize_count = resizes.clone();
        let (_, bars, _) = reply_ui::FIXTURES[0];
        let (_, details, _) = reply_ui::FIXTURES[6];
        let (window, harness) = rendered_fence(cx, "ui", bars);
        let block = cx.update(|cx| harness.read(cx).block.clone());
        cx.update(|cx| {
            block.update(cx, |block, _| {
                block.on_resize = Arc::new(move |_| {
                    resize_count.fetch_add(1, Ordering::Relaxed);
                });
            })
        });

        for (language, code, view, diagram) in [
            ("ui", details, Some("Details"), false),
            ("ui", "{\"type\":\"bar\"}", None, false),
            ("mermaid", "flowchart TD\n  A --> B", None, true),
            ("ui", bars, Some("Bar chart"), false),
            ("rust", "let a = 1;", None, false),
        ] {
            let before = resizes.load(Ordering::Relaxed);
            let content = CodeContent {
                source_start: 0,
                language: language.to_owned(),
                code: code.to_owned(),
            };
            cx.update_window(window, |_, window, cx| {
                block.update(cx, |block, cx| block.sync(&content, window, cx));
            })
            .expect("sync the block");
            settle_layout(cx, window);

            cx.update(|cx| {
                let block = block.read(cx);
                assert_eq!(block.reply_ui.as_ref().map(ReplyUi::name), view, "{code}");
                assert_eq!(block.diagram.is_some(), diagram, "{code}");
            });
            assert!(
                resizes.load(Ordering::Relaxed) > before,
                "the transcript measures the row again: {code}"
            );
        }
    }

    fn parsed_code(source: &str) -> Vec<MarkdownNode> {
        let ast = markdown::to_mdast(source, &markdown::ParseOptions::gfm())
            .expect("test Markdown parses");
        let mut blocks = Vec::new();

        fn visit(node: &markdown_ast::Node, source: &str, blocks: &mut Vec<MarkdownNode>) {
            if let Some(block) = parse_code(node, source, 0) {
                blocks.push(block);
            }
            if let Some(children) = node.children() {
                for child in children {
                    visit(child, source, blocks);
                }
            }
        }
        visit(&ast, source, &mut blocks);

        blocks
    }

    #[test]
    fn multiple_and_nested_fences_keep_code_language_and_distinct_identity() {
        let source = "- First item\n\n  ```rust\n  let answer = 42;\n  ```\n\n> ```python\n> print('hello')\n> ```\n";
        let blocks = parsed_code(source);
        let first = blocks[0].data::<CodeContent>().expect("Rust code data");
        let second = blocks[1].data::<CodeContent>().expect("Python code data");

        assert_eq!(blocks.len(), 2);
        assert_eq!(first.language, "rust");
        assert_eq!(first.code, "let answer = 42;");
        assert_eq!(second.language, "python");
        assert_eq!(second.code, "print('hello')");
        assert_ne!(first.source_start, second.source_start);
        assert!(source.contains(blocks[0].as_markdown()));
        assert!(source.contains(blocks[1].as_markdown()));
    }

    #[test]
    fn longer_fences_and_unclosed_streamed_code_use_the_real_markdown_parser() {
        let source = "````markdown\n```rust\nlet x = 1;\n```\n````";
        let blocks = parsed_code(source);

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].as_text(), "```rust\nlet x = 1;\n```");
        assert_eq!(blocks[0].as_markdown(), source);

        let partial = parsed_code("Before\n\n```rust\nlet answer");
        let completed = parsed_code("Before\n\n```rust\nlet answer = 42;\n```\nAfter");
        let partial = partial[0].data::<CodeContent>().expect("partial code");
        let completed = completed[0].data::<CodeContent>().expect("completed code");

        assert_eq!(partial.source_start, completed.source_start);
        assert_eq!(partial.code, "let answer");
        assert_eq!(completed.code, "let answer = 42;");
    }

    #[test]
    fn incremental_fragment_offsets_keep_the_same_code_block_identity() {
        let prefix = "Earlier paragraph.\n\n";
        let fragment = "```rust\nlet answer = 42;";
        let full = parsed_code(&format!("{prefix}{fragment}"));
        let fragment_ast = markdown::to_mdast(fragment, &markdown::ParseOptions::gfm())
            .expect("streamed Markdown fragment parses");
        let node = &fragment_ast.children().expect("document children")[0];
        let appended = parse_code(node, fragment, prefix.len()).expect("fragment is a code block");

        assert_eq!(
            full[0].data::<CodeContent>(),
            appended.data::<CodeContent>()
        );
        assert_eq!(full[0].as_markdown(), appended.as_markdown());
    }
}
