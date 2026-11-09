//! What a reply's provider-run web search shows: the step under way and the pages it cited.

use std::{borrow::Cow, ops::Range, sync::Arc, time::Duration};

use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, Size,
    avatar::Avatar,
    h_flex,
    hover_card::HoverCard,
    tag::Tag,
    text::{MarkdownNode, MarkdownParseContext, MarkdownPlugin, markdown_ast},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ElementId, FontWeight, Hsla, Image, Pixels, Window, assets, div, prelude::*,
    px, rems, white,
};
use halfstep_core::{WebActivity, WebSource};

use super::{conversation_web_link, favicons};
use crate::appearance::UiMetrics;

/// Longest search query shown in a status before it is cut.
const STATUS_QUERY_CHARACTERS: usize = 48;
/// Longest page path shown after its host in a status before it is cut.
const STATUS_PATH_CHARACTERS: usize = 32;
/// Longest site name on a source pill before it is cut.
const PILL_HOST_CHARACTERS: usize = 24;
/// A source card's widest line, in rems so it follows the text size.
const CARD_MAX_REMS: f32 = 18.;
/// Shorter than Kit's default, since a pill is small and its card is the point.
const CARD_OPEN_DELAY: Duration = Duration::from_millis(300);

/// The shimmering status for a web step: "Searching: rust 1.90…", "Reading docs.rs/rig…".
pub(super) fn status(activity: &WebActivity) -> String {
    match activity {
        WebActivity::Searching { query: Some(query) } if !query.trim().is_empty() => ongoing(
            format!("Searching: {}", cut(query.trim(), STATUS_QUERY_CHARACTERS)),
        ),
        WebActivity::Searching { .. } => "Searching the web…".to_owned(),
        WebActivity::Reading { url } => ongoing(format!("Reading {}", short_page(url))),
    }
}

/// `status` with a trailing ellipsis, unless cutting already ended it with one.
fn ongoing(mut status: String) -> String {
    if !status.ends_with('…') {
        status.push('…');
    }

    status
}

/// Shows inline citations, the "[example.com](https://example.com/page)" links a
/// reply writes after a passage, as pills that open a card on hover.
///
/// Claude's citations arrive as such links (Halfstep writes them), and ChatGPT
/// writes them itself. A link whose text is not its own host stays a link.
#[derive(Clone)]
pub(super) struct Citations {
    index: usize,
    sources: Vec<WebSource>,
}

impl Citations {
    pub(super) fn new(index: usize, sources: &[WebSource]) -> Self {
        Self {
            index,
            sources: sources.to_vec(),
        }
    }
}

/// A citation link found in the reply's Markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Citation {
    url: String,
    host: String,
    source_start: usize,
}

impl MarkdownPlugin for Citations {
    fn name(&self) -> &str {
        CITATION_NODE
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let citation = parse_citation(node, cx.offset())?;
        let host = citation.host.clone();

        Some(
            MarkdownNode::new(CITATION_NODE, citation)
                .text(host.clone())
                .accessibility_label(format!("Source: {host}")),
        )
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(citation) = node.data::<Citation>() else {
            return div().child(node.as_text().to_owned()).into_any_element();
        };
        // A reply may cite a page by a slightly different address than its
        // source, so fall back to a source on the same site for the title.
        let on_site = source_on_site(&self.sources, &citation.host);
        let title = self
            .sources
            .iter()
            .find(|source| source.url == citation.url)
            .or(on_site)
            .and_then(|source| source.title.clone());
        // Any link a reply names by its host draws as a pill, so only a site the
        // provider reported searching gets its icon asked for.
        let icon = on_site.and_then(|_| favicons::icon(&citation.host, cx));
        let id = ElementId::NamedInteger(
            format!("citation-{}", self.index).into(),
            citation.source_start as u64,
        );

        source_pill(id, &citation.url, &citation.host, title, icon, cx).into_any_element()
    }
}

/// The first of `sources` on `site`, a host as [`host`] gives it.
fn source_on_site<'a>(sources: &'a [WebSource], site: &str) -> Option<&'a WebSource> {
    sources.iter().find(|source| {
        conversation_web_link(&source.url)
            .and_then(|url| host(&url))
            .is_some_and(|source_site| source_site == site)
    })
}

const CITATION_NODE: &str = "halfstep-citation";

/// A link whose visible text is its own host, like "[docs.rs](https://docs.rs/rig)".
fn parse_citation(node: &markdown_ast::Node, offset: usize) -> Option<Citation> {
    let markdown_ast::Node::Link(link) = node else {
        return None;
    };
    let text = plain_text(&link.children)?;
    let url = conversation_web_link(&link.url)?;
    let host = host(&url)?;
    if text.trim() != host && text.trim() != url.host_str()? {
        return None;
    }

    Some(Citation {
        url: link.url.clone(),
        host,
        source_start: offset + link.position.as_ref()?.start.offset,
    })
}

/// `markdown` as shown, without the parentheses replies put around citations:
/// `text ([a.com](u), [b.org](v)).` becomes `text [a.com](u) [b.org](v).`, since
/// each citation already reads as its own pill. Code, fenced or inline, and an
/// escaped `\(` keep their bytes, so copied code matches the reply.
///
/// While `more` text is still to come, a trailing group that may yet turn out to be
/// citations is held back, so what is shown only ever grows. Code still open at the
/// end is shown as it is.
pub(super) fn without_citation_parens(markdown: &str, more: bool) -> Cow<'_, str> {
    let may_open = more && markdown.ends_with('(');
    if !markdown.contains("([") && !may_open {
        return Cow::Borrowed(markdown);
    }

    let mut shown = String::with_capacity(markdown.len());
    let mut prose_start = 0;
    for code in code_spans(markdown, more) {
        unwrap_groups(&markdown[prose_start..code.start], false, &mut shown);
        shown.push_str(&markdown[code.clone()]);
        prose_start = code.end;
    }
    unwrap_groups(&markdown[prose_start..], more, &mut shown);

    Cow::Owned(shown)
}

/// Appends `prose`, which holds no code, to `shown` without the parentheses around
/// citation groups. `more` means the message continues right after it.
fn unwrap_groups(prose: &str, more: bool, shown: &mut String) {
    let mut rest = prose;
    while let Some(open) = rest.find("([") {
        shown.push_str(&rest[..open]);
        rest = &rest[open..];

        let escaped = shown
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'\\')
            .count()
            % 2
            == 1;
        let group = if escaped {
            Group::Other
        } else {
            citation_group(rest)
        };
        match group {
            Group::Citations { links, len } => {
                shown.push_str(&links.join(" "));
                rest = &rest[len..];
            }
            Group::Unfinished if more => return,
            Group::Unfinished | Group::Other => {
                shown.push('(');
                rest = &rest[1..];
            }
        }
    }
    // A lone "(" at the very end may still open a group.
    match rest.strip_suffix('(') {
        Some(before) if more => shown.push_str(before),
        _ => shown.push_str(rest),
    }
}

/// The byte ranges of `markdown` that are code: fenced blocks, from their opening
/// line through their closing one, and inline code spans. Code still open at the
/// end runs to the end; an unmatched backtick in finished text is plain text.
fn code_spans(markdown: &str, more: bool) -> Vec<Range<usize>> {
    let bytes = markdown.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    let mut line_start = true;

    while at < bytes.len() {
        if line_start && let Some(fence) = fence(&markdown[at..]) {
            let end = fence_end(markdown, at, fence);
            spans.push(at..end);
            at = end;
            continue;
        }

        line_start = false;
        match bytes[at] {
            b'\\' => {
                at += if bytes.get(at + 1).is_some_and(u8::is_ascii_punctuation) {
                    2
                } else {
                    1
                }
            }
            b'`' => {
                let run = bytes[at..].iter().take_while(|&&byte| byte == b'`').count();
                match closing_run(&bytes[at + run..], run) {
                    Some(close) => {
                        spans.push(at..at + run + close);
                        at += run + close;
                    }
                    None if more => {
                        spans.push(at..bytes.len());
                        at = bytes.len();
                    }
                    None => at += run,
                }
            }
            b'\n' => {
                line_start = true;
                at += 1;
            }
            _ => at += 1,
        }
    }

    spans
}

/// A code fence opening `line`: its character and length, after any indent.
fn fence(line: &str) -> Option<(u8, usize)> {
    let marker = line.trim_start_matches([' ', '\t']).as_bytes();
    let character = *marker
        .first()
        .filter(|&&byte| matches!(byte, b'`' | b'~'))?;
    let len = marker.iter().take_while(|&&byte| byte == character).count();

    (len >= 3).then_some((character, len))
}

/// Where the fenced block opening at `start` ends: after its closing line, or at
/// the end of `markdown` when it has none yet.
fn fence_end(markdown: &str, start: usize, (character, len): (u8, usize)) -> usize {
    let mut at = markdown[start..]
        .find('\n')
        .map_or(markdown.len(), |end| start + end + 1);

    while at < markdown.len() {
        let line_end = markdown[at..]
            .find('\n')
            .map_or(markdown.len(), |end| at + end + 1);
        let line = markdown[at..line_end].trim();
        let closes = line.len() >= len && line.bytes().all(|byte| byte == character);
        if closes {
            return line_end;
        }
        at = line_end;
    }

    markdown.len()
}

/// The end of the first run of exactly `run` backticks in `bytes`, which closes an
/// inline code span opened by such a run.
fn closing_run(bytes: &[u8], run: usize) -> Option<usize> {
    let mut at = 0;

    while at < bytes.len() {
        if bytes[at] != b'`' {
            at += 1;
            continue;
        }

        let len = bytes[at..].iter().take_while(|&&byte| byte == b'`').count();
        if len == run {
            return Some(at + len);
        }
        at += len;
    }

    None
}

enum Group<'a> {
    /// Parentheses around nothing but citations, `len` bytes long with them.
    Citations {
        links: Vec<&'a str>,
        len: usize,
    },
    /// The text ends while it could still be a group of citations.
    Unfinished,
    Other,
}

/// Reads `([a.com](u), [b.org](<v>))` at the start of `text`, which begins with `([`.
fn citation_group(text: &str) -> Group<'_> {
    let mut links = Vec::new();
    let mut sites = Vec::new();
    let mut at = 1;

    loop {
        let Some(len) = link_len(&text[at..]) else {
            return Group::Other;
        };
        let Some(len) = len else {
            return Group::Unfinished;
        };
        let link = &text[at..at + len];
        let Some(site) = citation_site(link) else {
            return Group::Other;
        };
        // Several pages of one site read as one pill.
        if !sites.contains(&site) {
            sites.push(site);
            links.push(link);
        }
        at += len;

        let separator = text[at..]
            .bytes()
            .take_while(|byte| matches!(byte, b',' | b' '))
            .count();
        at += separator;
        match text.as_bytes().get(at) {
            None => return Group::Unfinished,
            Some(b')') => return Group::Citations { links, len: at + 1 },
            Some(b'[') if separator > 0 => {}
            Some(_) => return Group::Other,
        }
    }
}

/// The length of the Markdown link at the start of `text`: `Some(None)` when the
/// text ends inside one, `None` when it is not a link.
fn link_len(text: &str) -> Option<Option<usize>> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }

    let mut at = 1;
    let label = bytes[at..]
        .iter()
        .position(|&byte| matches!(byte, b']' | b'[' | b'\n'));
    let Some(label) = label else {
        return Some(None);
    };
    at += label;
    if bytes[at] != b']' {
        return None;
    }
    at += 1;
    match bytes.get(at) {
        None => return Some(None),
        Some(b'(') => at += 1,
        Some(_) => return None,
    }

    let angle = bytes.get(at) == Some(&b'<');
    let end = bytes[at..].iter().position(|&byte| match angle {
        true => matches!(byte, b'>' | b'\n'),
        // A bare address with its own parentheses is left alone.
        false => matches!(byte, b'(' | b')') || byte.is_ascii_whitespace(),
    });
    let Some(end) = end else {
        return Some(None);
    };
    at += end;
    if angle {
        if bytes[at] != b'>' {
            return None;
        }
        at += 1;
    }

    match bytes.get(at) {
        None => Some(None),
        Some(b')') => Some(Some(at + 1)),
        Some(_) => None,
    }
}

/// The site a whole Markdown link names, when the [`Citations`] plugin draws it as a pill.
fn citation_site(link: &str) -> Option<String> {
    let (label, destination) = link
        .strip_prefix('[')
        .and_then(|link| link.strip_suffix(')'))
        .and_then(|link| link.split_once("]("))?;
    let destination = destination
        .strip_prefix('<')
        .and_then(|destination| destination.strip_suffix('>'))
        .unwrap_or(destination);
    let url = conversation_web_link(destination)?;
    let site = host(&url)?;

    (site == label || url.host_str() == Some(label)).then_some(site)
}

/// A link's text when it is plain, or one GFM autolink such as "www.example.com".
fn plain_text(children: &[markdown_ast::Node]) -> Option<&str> {
    match children {
        [markdown_ast::Node::Text(text)] => Some(&text.value),
        [markdown_ast::Node::Link(link)] => plain_text(&link.children),
        _ => None,
    }
}

/// The cited pages that no inline citation in `content` points at, as a row of
/// pills under the reply, or `None` when every source is cited in the text.
pub(super) fn sources(
    index: usize,
    sources: &[WebSource],
    content: &str,
    metrics: UiMetrics,
    cx: &mut App,
) -> Option<AnyElement> {
    let links: Vec<_> = sources
        .iter()
        .enumerate()
        .filter(|(_, source)| !content.contains(source.url.as_str()))
        .filter_map(|(position, source)| {
            let url = conversation_web_link(&source.url)?;
            let host = host(&url)?;
            let id = ElementId::NamedInteger(format!("source-{index}").into(), position as u64);

            let icon = favicons::icon(&host, cx);

            Some(source_pill(
                id,
                &source.url,
                &host,
                source.title.clone(),
                icon,
                cx,
            ))
        })
        .collect();

    if links.is_empty() {
        return None;
    }

    let row = h_flex()
        .id(("sources", index))
        .debug_selector(move || format!("message-{index}-sources"))
        .flex_wrap()
        .items_center()
        .gap(metrics.spacing(4.))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Sources"),
        )
        .children(links);

    Some(row.into_any_element())
}

/// A cited page as a small pill with its site's icon and name. Hovering shows a
/// card with the page title; clicking opens the page in the browser.
fn source_pill(
    id: ElementId,
    url: &str,
    host: &str,
    title: Option<String>,
    icon: Option<Arc<Image>>,
    cx: &mut App,
) -> HoverCard {
    let glyph = cx.theme().muted_foreground;
    let link = conversation_web_link(url);
    let name = cut(host, PILL_HOST_CHARACTERS);
    let card_host = host.to_owned();
    let card_icon = icon.clone();
    let card_title = title.unwrap_or_else(|| url.to_owned());
    let selector = format!("source-pill {host}");
    let card_selector = format!("source-card {host}");

    HoverCard::new(id.clone())
        .open_delay(CARD_OPEN_DELAY)
        .trigger(
            div()
                .id(id)
                .debug_selector(move || selector.clone())
                .cursor_pointer()
                .when_some(link, |pill, link| {
                    pill.on_click(move |_, _, cx| cx.open_url(link.as_str()))
                })
                .child(
                    Tag::secondary()
                        .rounded_full()
                        .with_size(Size::XSmall)
                        .gap_1()
                        .child(site_icon(icon, px(12.), glyph))
                        .child(name),
                ),
        )
        .content(move |_, window, cx| {
            let selector = card_selector.clone();

            v_flex()
                .debug_selector(move || selector.clone())
                .gap_1()
                .max_w(
                    rems(CARD_MAX_REMS)
                        .to_pixels(window.rem_size())
                        .min(window.viewport_size().width * 0.8),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(site_icon(card_icon.clone(), px(16.), glyph))
                        .child(div().min_w_0().truncate().child(card_host.clone())),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .line_clamp(3)
                        .child(card_title.clone()),
                )
        })
}

/// The site's icon, or Kit's globe while it loads or when the site has none.
///
/// Site icons are drawn for light browser chrome, and many, like GitHub's, are a
/// dark mark on a transparent background. So a loaded icon sits on a white disc
/// in both themes, as browsers do in dark mode; the globe keeps Kit's colors.
/// A site's icon, or a globe in `glyph` when it has none. Kit's avatar draws its
/// placeholder in the background color, which is near black in dark mode.
fn site_icon(icon: Option<Arc<Image>>, size: Pixels, glyph: Hsla) -> Avatar {
    let avatar = Avatar::new()
        .with_size(Size::Size(size))
        // Sized to sit inside the avatar's border: Kit sizes the placeholder on
        // its own, which at 12 pt overflows the circle and pushes it off center.
        // An even whole size leaves the same whole margin on each side; a
        // fractional one rasterizes half a pixel to the left.
        .placeholder(
            Icon::new(assets::IconName::Globe)
                .size(px((f32::from(size) * 0.33).round() * 2.))
                .flex_shrink_0()
                .text_color(glyph),
        );

    match icon {
        Some(icon) => avatar.bg(white()).src(icon),
        None => avatar,
    }
}

fn short_page(url: &str) -> String {
    let Some(url) = conversation_web_link(url) else {
        return "a page".to_owned();
    };
    let Some(host) = host(&url) else {
        return "a page".to_owned();
    };
    let path = url.path().trim_end_matches('/');

    if path.is_empty() {
        return host;
    }

    format!("{host}{}", cut(path, STATUS_PATH_CHARACTERS))
}

fn host(url: &gpui_kit::http_client::Url) -> Option<String> {
    let host = url.host_str()?;

    Some(host.strip_prefix("www.").unwrap_or(host).to_owned())
}

/// `text` up to `limit` characters, with an ellipsis when cut.
fn cut(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_view::{ChatView, alignment_tests::fixture_with};
    use gpui_kit::{
        AppContext, Bounds, Point, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
        size,
    };
    use halfstep_core::SessionSnapshot;

    const CITED_URL: &str =
        "https://github.com/NousResearch/hermes-agent/blob/main/website/docs/index.mdx";
    const LONG_TITLE: &str =
        "hermes-agent/website/docs/index.mdx at main · NousResearch/hermes-agent · GitHub";
    const WINDOW_WIDTH: f32 = 300.;

    /// The citations in `markdown`, as the plugin parses them.
    fn citations(markdown: &str) -> Vec<Citation> {
        fn walk(node: &markdown_ast::Node, found: &mut Vec<Citation>) {
            if let Some(citation) = parse_citation(node, 0) {
                found.push(citation);
                return;
            }
            for child in node.children().into_iter().flatten() {
                walk(child, found);
            }
        }

        let tree = markdown::to_mdast(markdown, &markdown::ParseOptions::gfm()).unwrap();
        let mut found = Vec::new();
        walk(&tree, &mut found);

        found
    }

    #[test]
    fn links_named_by_their_host_are_citations() {
        let found = citations(
            "Claude ([docs.rs](<https://docs.rs/rig>)), ChatGPT \
             ([www.example.com](https://www.example.com/a?utm_source=chatgpt.com)), \
             [the docs](https://docs.rs/rig), [docs.rs](file:///etc/hosts), \
             [other.org](https://docs.rs/rig).",
        );

        let hosts: Vec<_> = found
            .iter()
            .map(|citation| citation.host.as_str())
            .collect();
        assert_eq!(hosts, ["docs.rs", "example.com"]);
        assert_eq!(found[0].url, "https://docs.rs/rig");
        assert_eq!(
            found[1].url,
            "https://www.example.com/a?utm_source=chatgpt.com"
        );
    }

    #[test]
    fn only_reported_sources_count_as_cited_sites() {
        let sources = [
            WebSource {
                url: "https://www.docs.rs/rig".to_owned(),
                title: Some("rig".to_owned()),
            },
            WebSource {
                url: "file:///etc/hosts".to_owned(),
                title: None,
            },
        ];

        assert!(source_on_site(&sources, "docs.rs").is_some());
        assert!(source_on_site(&sources, "example.com").is_none());
        assert!(source_on_site(&sources, "etc").is_none());
        assert!(source_on_site(&[], "docs.rs").is_none());
    }

    #[test]
    fn parentheses_around_citations_are_not_shown() {
        let shown = |markdown: &str| without_citation_parens(markdown, false).into_owned();

        assert_eq!(
            shown("Docs. ([github.com](https://github.com/a?utm_source=chatgpt.com))"),
            "Docs. [github.com](https://github.com/a?utm_source=chatgpt.com)"
        );
        assert_eq!(
            shown(
                "Both ([docs.rs](<https://docs.rs/rig>), [www.example.com](https://www.example.com/))."
            ),
            "Both [docs.rs](<https://docs.rs/rig>) [www.example.com](https://www.example.com/)."
        );
        // Cases from Claude replies, where Halfstep writes the citations.
        let hermes =
            "[hermes-agent.nousresearch.com](<https://hermes-agent.nousresearch.com/docs/>)";
        assert_eq!(
            shown(&format!("macOS, Windows, and Linux ({hermes}).")),
            format!("macOS, Windows, and Linux {hermes}.")
        );
        assert_eq!(
            shown(&format!("Run the base app. ({hermes})")),
            format!("Run the base app. {hermes}")
        );
        assert_eq!(
            shown(&format!(
                "A desktop app ({hermes}) (`fathah/hermes-desktop` on GitHub)."
            )),
            format!("A desktop app {hermes} (`fathah/hermes-desktop` on GitHub).")
        );
        assert_eq!(
            shown(&format!(
                "Install it ({hermes}, [hermes-agent.nousresearch.com](<https://hermes-agent.nousresearch.com/desktop>), [docs.rs](<https://docs.rs/rig>))."
            )),
            format!("Install it {hermes} [docs.rs](<https://docs.rs/rig>).")
        );
        for unchanged in [
            "A note (see [the docs](https://docs.rs/rig)).",
            "Mixed ([docs.rs](https://docs.rs/rig) and more).",
            "Wiki ([en.wikipedia.org](https://en.wikipedia.org/wiki/Rust_(language))).",
            "Local ([etc](file:///etc/hosts)).",
            "Plain (text) and [docs.rs](https://docs.rs/rig).",
        ] {
            assert_eq!(shown(unchanged), unchanged);
        }
    }

    #[test]
    fn a_streaming_citation_group_is_held_until_it_closes() {
        let full = "Docs ([github.com](https://github.com/a), [docs.rs](https://docs.rs/b)) end.";
        let finished = without_citation_parens(full, false).into_owned();

        // Every prefix shows a prefix of the finished text, so the view only appends.
        for end in (0..=full.len()).filter(|&end| full.is_char_boundary(end)) {
            let shown = without_citation_parens(&full[..end], true);
            assert!(
                finished.starts_with(shown.as_ref()),
                "prefix {:?} shows {shown:?}",
                &full[..end]
            );
        }
        assert_eq!(
            without_citation_parens("Docs ([github.com](https://gith", true),
            "Docs "
        );
        assert_eq!(
            without_citation_parens("Docs ([github.com](https://gith", false),
            "Docs ([github.com](https://gith"
        );
    }

    #[test]
    fn code_and_escaped_parentheses_keep_their_bytes() {
        let shown = |markdown: &str| without_citation_parens(markdown, false).into_owned();
        let cited = "([docs.rs](https://docs.rs/rig))";

        let fenced = format!("```text\nDocs {cited}.\n```\nAfter {cited}.");
        assert_eq!(
            shown(&fenced),
            format!("```text\nDocs {cited}.\n```\nAfter [docs.rs](https://docs.rs/rig).")
        );
        let indented = format!("1. Run:\n   ~~~~\n   x {cited}\n   ~~~~\n");
        assert_eq!(shown(&indented), indented);
        for unchanged in [
            format!("Use `{cited}` here."),
            format!("Use ``a ` {cited}`` here."),
            format!(r"Literal \{cited} text."),
        ] {
            assert_eq!(shown(&unchanged), unchanged);
        }
        assert_eq!(
            shown(&format!(r"A slash \\{cited}.")),
            r"A slash \\[docs.rs](https://docs.rs/rig).",
            "an escaped backslash does not escape the parenthesis"
        );
        assert_eq!(
            shown(&format!("A stray ` then {cited}.")),
            "A stray ` then [docs.rs](https://docs.rs/rig).",
            "an unmatched backtick in finished text is not code"
        );
    }

    #[test]
    fn code_still_streaming_shows_as_it_is() {
        let open_fence = "```\nDocs ([docs.rs](https://docs.rs/rig";
        assert_eq!(without_citation_parens(open_fence, true), open_fence);

        let full = "Docs ([docs.rs](https://docs.rs/a)).\n```\nx ([docs.rs](https://docs.rs/b))\n```\nEnd `([docs.rs](https://docs.rs/c))` ([docs.rs](https://docs.rs/d)).";
        let finished = without_citation_parens(full, false).into_owned();
        assert!(finished.contains("x ([docs.rs](https://docs.rs/b))\n"));
        assert!(finished.contains("`([docs.rs](https://docs.rs/c))`"));
        assert!(finished.ends_with(" [docs.rs](https://docs.rs/d)."));
        // The view only appends while code closes as it should.
        for end in (0..=full.len()).filter(|&end| full.is_char_boundary(end)) {
            let shown = without_citation_parens(&full[..end], true);
            assert!(
                finished.starts_with(shown.as_ref()),
                "prefix {:?} shows {shown:?}",
                &full[..end]
            );
        }
    }

    #[gpui::test]
    fn what_the_user_wrote_shows_as_written(cx: &mut TestAppContext) {
        let mut session = reply("Fine.");
        let written = "See ([docs.rs](https://docs.rs/rig)).\n```\nfn x() ([docs.rs](https://docs.rs/rig))\n```";
        session.messages[0].content = written.to_owned();
        let code = "```\nfn x() ([docs.rs](https://docs.rs/rig))\n```";
        session.messages[1].content = format!("Here:\n{code}");

        let (cx, view) = open(session, cx);

        let (user, assistant) = view.read_with(&cx, |chat, _| {
            (
                chat.message_views[0].displayed.clone(),
                chat.message_views[1].displayed.clone(),
            )
        });
        assert_eq!(user, written, "user text is never rewritten");
        assert!(
            assistant.ends_with(code),
            "the code block Copy reads is the reply's: {assistant:?}"
        );
    }

    fn reply(content: &str) -> SessionSnapshot {
        serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Sources fixture",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "paused": false,
            "last_error": null,
            "messages": [
                {
                    "id": "00000000-0000-0000-0000-000000000002",
                    "role": "User",
                    "content": "Where are the Hermes docs?",
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": null
                },
                {
                    "id": "00000000-0000-0000-0000-000000000003",
                    "role": "Assistant",
                    "content": content,
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": "00000000-0000-0000-0000-000000000004"
                }
            ],
            "pending": [],
            "runs": [{
                "id": "00000000-0000-0000-0000-000000000004",
                "input_id": "00000000-0000-0000-0000-000000000002",
                "assistant_id": "00000000-0000-0000-0000-000000000003",
                "selection": {"provider": "Anthropic", "model": "fixture"},
                "status": "Complete",
                "error": null,
                "context": {
                    "message_count": 0,
                    "working_state_sources": [],
                    "utf8_bytes": 0,
                    "budget_bytes": 0,
                    "resumed_partial": false
                },
                "sources": [
                    {"url": CITED_URL, "title": LONG_TITLE},
                    {"url": "https://hermes-agent.nousresearch.com/docs/", "title": "Hermes Agent docs"}
                ]
            }],
            "working_state": []
        }))
        .expect("valid sources fixture")
    }

    fn open(
        session: SessionSnapshot,
        cx: &mut TestAppContext,
    ) -> (VisualTestContext, gpui_kit::Entity<ChatView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(UiMetrics::default());
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(WINDOW_WIDTH), px(480.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| fixture_with(session, window, cx)),
            )
            .expect("open sources fixture")
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        draw(&mut window_cx);

        (window_cx, view)
    }

    fn draw(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    fn bounds(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<gpui_kit::Pixels>> {
        // `debug_bounds` wants a static selector; leaking a few test strings is fine.
        let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());

        cx.debug_bounds(selector)
    }

    #[gpui::test]
    fn a_citation_is_a_pill_whose_card_stays_inside_the_window(cx: &mut TestAppContext) {
        // Leading the reply puts the pill at the column's left edge, where a card
        // centered on it would cross the window edge.
        let content = format!(
            "([github.com](<{CITED_URL}>)) hosts the Hermes docs, next to the \
             agent's website sources."
        );
        let (mut cx, _) = open(reply(&content), cx);
        let pill = bounds(&mut cx, "source-pill github.com").expect("inline pill drawn");

        cx.simulate_mouse_move(pill.center(), None, Default::default());
        draw(&mut cx);
        cx.executor()
            .advance_clock(CARD_OPEN_DELAY + Duration::from_millis(50));
        cx.run_until_parked();
        draw(&mut cx);

        let card = bounds(&mut cx, "source-card github.com").expect("card shown on hover");
        assert!(
            card.size.width / 2. > pill.center().x,
            "a centered card would overflow, so this checks clamping: {card:?}, {pill:?}"
        );
        // The card's text sits inside Kit's padding and border, 13 px each side.
        assert!(
            card.left() >= px(13.),
            "card inside the left edge: {card:?}"
        );
        assert!(
            card.right() <= px(WINDOW_WIDTH - 13.),
            "card inside the right edge: {card:?}"
        );

        // Only the page left uncited in the text gets a row under the reply.
        let row = bounds(&mut cx, "message-1-sources").expect("uncited source listed");
        assert!(bounds(&mut cx, "source-pill hermes-agent.nousresearch.com").is_some());
        assert!(row.top() > pill.bottom(), "the row sits under the reply");
    }

    #[gpui::test]
    fn clicking_a_pill_opens_its_page(cx: &mut TestAppContext) {
        let content = format!("The docs ([github.com](<{CITED_URL}>)).");
        let (mut cx, _) = open(reply(&content), cx);
        let pill = bounds(&mut cx, "source-pill github.com").expect("inline pill drawn");

        cx.simulate_click(pill.center(), Default::default());

        assert_eq!(cx.opened_url().as_deref(), Some(CITED_URL));
    }

    #[gpui::test]
    fn no_sources_row_when_every_source_is_cited_inline(cx: &mut TestAppContext) {
        let content = format!(
            "See ([github.com](<{CITED_URL}>)) and \
             ([hermes-agent.nousresearch.com](<https://hermes-agent.nousresearch.com/docs/>))."
        );
        let (mut cx, view) = open(reply(&content), cx);

        assert!(bounds(&mut cx, "source-pill github.com").is_some());
        assert!(bounds(&mut cx, "message-1-sources").is_none());
        let displayed = view.read_with(&cx, |chat, _| chat.message_views[1].displayed.clone());
        assert!(
            !displayed.contains("([") && !displayed.contains(">))"),
            "pills are shown without parentheses: {displayed:?}"
        );
    }

    #[test]
    fn statuses_name_the_query_or_the_page() {
        let searching = WebActivity::Searching {
            query: Some(" rust 1.90 release notes ".into()),
        };
        let unnamed = WebActivity::Searching { query: None };
        let reading = WebActivity::Reading {
            url: "https://www.docs.rs/rig-core/latest/rig/completion/index.html".into(),
        };
        let home = WebActivity::Reading {
            url: "https://example.com/".into(),
        };
        let local = WebActivity::Reading {
            url: "file:///etc/hosts".into(),
        };

        assert_eq!(status(&searching), "Searching: rust 1.90 release notes…");
        assert_eq!(status(&unnamed), "Searching the web…");
        assert_eq!(
            status(&reading),
            "Reading docs.rs/rig-core/latest/rig/completion/…"
        );
        assert_eq!(status(&home), "Reading example.com…");
        assert_eq!(
            status(&local),
            "Reading a page…",
            "a non-web address is never shown"
        );
    }
}
