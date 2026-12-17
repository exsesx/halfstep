//! Provider-run web search and page reading: tool definitions and what their stream items mean.

use halfstep_core::{WebActivity, WebSource};
use rig_core::completion::ProviderToolDefinition;
use serde_json::{Value, json};
use url::Url;

/// Searches or page reads one Claude reply may make, each.
///
/// Bounds a reply's added input tokens and, for search, its per-search fee.
const CLAUDE_MAX_USES: u32 = 3;

/// The most input tokens one page read adds to a Claude reply; longer pages are cut.
const CLAUDE_FETCH_MAX_CONTENT_TOKENS: u32 = 20_000;

/// Claude's server-run search and page reading.
///
/// Tool definitions open the cached prompt prefix, so these stay byte-identical
/// across replies: no dates, counts, or other per-request values.
pub(crate) fn claude_tools() -> Vec<ProviderToolDefinition> {
    vec![
        ProviderToolDefinition::new("web_search_20250305")
            .with_config("name", json!("web_search"))
            .with_config("max_uses", json!(CLAUDE_MAX_USES)),
        ProviderToolDefinition::new("web_fetch_20250910")
            .with_config("name", json!("web_fetch"))
            .with_config("max_uses", json!(CLAUDE_MAX_USES))
            .with_config("max_content_tokens", json!(CLAUDE_FETCH_MAX_CONTENT_TOKENS)),
    ]
}

/// OpenAI's hosted search, which reasoning models also use to open pages.
pub(crate) fn openai_tool() -> ProviderToolDefinition {
    ProviderToolDefinition::new("web_search")
}

/// Gemini's hosted Google Search grounding and URL reading.
pub(crate) fn gemini_tools() -> Vec<ProviderToolDefinition> {
    vec![
        ProviderToolDefinition::new("google_search"),
        ProviderToolDefinition::new("url_context"),
    ]
}

/// The web step a provider stream item starts, if it is one.
///
/// Reads a Claude `server_tool_use` block, an OpenAI `web_search_call` item, or a
/// Gemini `google_search_call` / `url_context_call` step. Results and every other
/// item are not steps.
pub(crate) fn activity(item: &Value) -> Option<WebActivity> {
    match item.get("type")?.as_str()? {
        "server_tool_use" => {
            let input = item.get("input");
            let text = |key| input?.get(key)?.as_str().map(str::to_owned);

            match item.get("name")?.as_str()? {
                "web_search" => Some(WebActivity::Searching {
                    query: text("query"),
                }),
                "web_fetch" => page(text("url")?),
                _ => None,
            }
        }
        "web_search_call" => {
            let Some(action) = item.get("action").filter(|action| !action.is_null()) else {
                return Some(WebActivity::Searching { query: None });
            };
            let text = |key| action.get(key)?.as_str().map(str::to_owned);

            match action.get("type")?.as_str()? {
                "search" => Some(WebActivity::Searching {
                    query: text("query")
                        .or_else(|| action.get("queries")?.get(0)?.as_str().map(str::to_owned)),
                }),
                "open_page" | "find_in_page" => page(text("url")?),
                _ => None,
            }
        }
        "google_search_call" => {
            let arguments = item.get("arguments");
            let query = arguments
                .and_then(|args| args.get("query").and_then(Value::as_str))
                .or_else(|| {
                    arguments
                        .and_then(|args| args.pointer("/queries/0"))
                        .and_then(Value::as_str)
                })
                .map(str::to_owned);

            Some(WebActivity::Searching { query })
        }
        "url_context_call" => {
            let arguments = item.get("arguments");
            let url = arguments
                .and_then(|args| args.pointer("/urls/0").and_then(Value::as_str))
                .or_else(|| arguments.and_then(|args| args.get("url").and_then(Value::as_str)))?;

            page(url.to_owned())
        }
        _ => None,
    }
}

/// Successfully fetched pages are sources even when the answer has no URL citation.
pub(crate) fn fetched_sources(item: &Value) -> Vec<WebSource> {
    match item.get("type").and_then(Value::as_str) {
        Some("web_fetch_tool_result") => {
            if item["content"]["type"] != "web_fetch_result" {
                return Vec::new();
            }

            item["content"]["url"]
                .as_str()
                .and_then(|url| {
                    source(
                        url,
                        item.pointer("/content/content/title")
                            .and_then(Value::as_str),
                    )
                })
                .into_iter()
                .collect()
        }
        Some("url_context_result") => item
            .get("result")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| {
                !matches!(
                    entry.get("status").and_then(Value::as_str),
                    Some("unsafe" | "error" | "failed")
                )
            })
            .filter_map(|entry| {
                let url = entry
                    .get("url")
                    .or_else(|| entry.get("retrieved_url"))
                    .and_then(Value::as_str)?;
                let title = entry.get("title").and_then(Value::as_str);

                source(url, title)
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Separates text around provider-run web steps for both stream adapters.
pub(crate) fn paragraphs(stream: halfstep_core::ChatStream) -> halfstep_core::ChatStream {
    Box::pin(Paragraphs {
        stream,
        wrote_text: false,
        after_web_step: false,
        queued: None,
    })
}

struct Paragraphs {
    stream: halfstep_core::ChatStream,
    wrote_text: bool,
    after_web_step: bool,
    queued: Option<halfstep_core::StreamEvent>,
}

impl futures_util::Stream for Paragraphs {
    type Item = Result<halfstep_core::StreamEvent, halfstep_core::BackendError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;

        if let Some(event) = self.queued.take() {
            return Poll::Ready(Some(Ok(event)));
        }

        match self.stream.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(Some(Ok(event))) => {
                match &event {
                    halfstep_core::StreamEvent::Web(_) => self.after_web_step = true,
                    halfstep_core::StreamEvent::TextDelta(text) if !text.is_empty() => {
                        let separate = self.after_web_step && self.wrote_text;
                        self.after_web_step = false;
                        self.wrote_text = true;
                        if separate {
                            self.queued = Some(event);

                            return Poll::Ready(Some(Ok(halfstep_core::StreamEvent::TextDelta(
                                "\n\n".into(),
                            ))));
                        }
                    }
                    _ => {}
                }

                Poll::Ready(Some(Ok(event)))
            }
        }
    }
}

fn page(url: String) -> Option<WebActivity> {
    web_url(&url).map(|_| WebActivity::Reading { url })
}

/// A cited page, when `url` is a web address.
pub(crate) fn source(url: &str, title: Option<&str>) -> Option<WebSource> {
    let url = web_url(url)?;

    Some(WebSource {
        url: url.into(),
        title: title
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
    })
}

/// The pages a finished Rig text part cites.
pub(crate) fn cited(text: &rig_core::message::Text) -> Vec<WebSource> {
    use rig_core::message::SourceLocation;

    let mut sources: Vec<WebSource> = Vec::new();

    for citation in text.citations() {
        for cited in &citation.sources {
            let SourceLocation::Url { url } = &cited.location else {
                continue;
            };
            let Some(source) = source(url, cited.title.as_deref()) else {
                continue;
            };

            if !sources.iter().any(|known| known.url == source.url) {
                sources.push(source);
            }
        }
    }

    sources
}

/// Markdown links to `sources`, written after the passage that cites them.
///
/// Claude marks citations on text blocks rather than in the text, so Halfstep writes
/// them as " ([example.com](<https://example.com/page>))".
pub(crate) fn inline_citation(sources: &[WebSource]) -> Option<String> {
    let links: Vec<String> = sources
        .iter()
        .filter_map(|source| {
            let url = web_url(&source.url)?;
            let host = url.host_str()?.trim_start_matches("www.");
            let host = host.trim_start_matches('[').trim_end_matches(']');

            // `Url` percent-encodes `<`, `>`, and spaces, so the angle form cannot break.
            Some(format!("[{host}](<{url}>)"))
        })
        .collect();

    if links.is_empty() {
        return None;
    }

    Some(format!(" ({})", links.join(", ")))
}

fn web_url(text: &str) -> Option<Url> {
    Url::parse(text)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_server_tool_uses_become_steps() {
        let search = json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "rust 1.90 release"}});
        let fetch = json!({"type": "server_tool_use", "id": "srvtoolu_2", "name": "web_fetch", "input": {"url": "https://blog.rust-lang.org/"}});
        let result =
            json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []});
        let local_file = json!({"type": "server_tool_use", "name": "web_fetch", "input": {"url": "file:///etc/hosts"}});

        assert_eq!(
            activity(&search),
            Some(WebActivity::Searching {
                query: Some("rust 1.90 release".into())
            })
        );
        assert_eq!(
            activity(&fetch),
            Some(WebActivity::Reading {
                url: "https://blog.rust-lang.org/".into()
            })
        );
        assert_eq!(activity(&result), None);
        assert_eq!(activity(&local_file), None);
    }

    #[test]
    fn openai_search_calls_become_steps() {
        let pending = json!({"type": "web_search_call", "id": "ws_1", "status": "in_progress"});
        let searched = json!({"type": "web_search_call", "action": {"type": "search", "queries": ["halfstep app"]}});
        let opened = json!({"type": "web_search_call", "action": {"type": "open_page", "url": "https://example.com/a"}});
        let unknown_page =
            json!({"type": "web_search_call", "action": {"type": "open_page", "url": null}});

        assert_eq!(
            activity(&pending),
            Some(WebActivity::Searching { query: None })
        );
        assert_eq!(
            activity(&searched),
            Some(WebActivity::Searching {
                query: Some("halfstep app".into())
            })
        );
        assert_eq!(
            activity(&opened),
            Some(WebActivity::Reading {
                url: "https://example.com/a".into()
            })
        );
        assert_eq!(activity(&unknown_page), None);
    }

    #[test]
    fn gemini_web_steps_and_fetched_pages_map_cleanly() {
        let search_single =
            json!({"type": "google_search_call", "arguments": {"query": "rust 1.99"}});
        let search_many =
            json!({"type": "google_search_call", "arguments": {"queries": ["halfstep", "gpui"]}});
        let url_call = json!({"type": "url_context_call", "arguments": {"urls": ["https://aistudio.google.com/docs"]}});
        let url_result = json!({
            "type": "url_context_result",
            "result": [
                {"url": "https://aistudio.google.com/docs", "title": "Gemini API", "status": "success"},
                {"url": "https://blocked.example/x", "status": "unsafe"}
            ]
        });

        assert_eq!(
            activity(&search_single),
            Some(WebActivity::Searching {
                query: Some("rust 1.99".into())
            })
        );
        assert_eq!(
            activity(&search_many),
            Some(WebActivity::Searching {
                query: Some("halfstep".into())
            })
        );
        assert_eq!(
            activity(&url_call),
            Some(WebActivity::Reading {
                url: "https://aistudio.google.com/docs".into()
            })
        );
        assert_eq!(
            fetched_sources(&url_result),
            vec![WebSource {
                url: "https://aistudio.google.com/docs".into(),
                title: Some("Gemini API".into()),
            }]
        );
    }

    #[test]
    fn inline_citations_are_markdown_links_that_cannot_break() {
        let sources = [
            source("https://www.example.com/a b)c", Some("Example")).unwrap(),
            source("https://docs.rs/rig-core", None).unwrap(),
        ];

        let inline = inline_citation(&sources).unwrap();

        assert_eq!(
            inline,
            " ([example.com](<https://www.example.com/a%20b)c>), [docs.rs](<https://docs.rs/rig-core>))"
        );
        assert!(source("javascript:alert(1)", None).is_none());
        assert!(inline_citation(&[]).is_none());
    }
}
