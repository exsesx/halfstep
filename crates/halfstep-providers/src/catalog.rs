//! Live model metadata. Catalog access never grants permission to run inference.

use halfstep_core::{BackendError, FailureKind, Provider, ReasoningEffort};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AvailableModel, failure, network_failure, reasoning, responses};

/// Optional provider facts persisted alongside each catalog entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelMetadata {
    /// Provider-reported input limit, or total context window when that is all it publishes.
    pub context_window: Option<usize>,
    /// Maximum output, including reasoning tokens.
    pub max_output_tokens: Option<u64>,
    /// Provider-reported model line, when available.
    pub family: Option<String>,
    /// Whether the provider accepts disabling thinking.
    pub can_disable_thinking: Option<bool>,
    /// Whether the provider accepts its hosted web search tool.
    pub web_search: Option<bool>,
    /// The thinking effort levels the provider reports, lightest first.
    pub effort_levels: Option<Vec<ReasoningEffort>>,
}

pub(crate) async fn models(
    provider: Provider,
    key: &str,
    http: &reqwest::Client,
) -> Result<Vec<AvailableModel>, BackendError> {
    let endpoint = match provider {
        Provider::Anthropic => "https://api.anthropic.com/v1/models",
        Provider::OpenAi => "https://api.openai.com/v1/models",
        Provider::Gemini => "https://generativelanguage.googleapis.com/v1beta/models",
        Provider::OpenRouter => "https://openrouter.ai/api/v1/models",
        Provider::ChatGpt => {
            return Err(failure(
                FailureKind::Configuration,
                "ChatGPT requires its account catalog.",
            ));
        }
    };

    crate::network::bounded(fetch(provider, key, http, endpoint)).await
}

async fn fetch(
    provider: Provider,
    key: &str,
    http: &reqwest::Client,
    endpoint: &str,
) -> Result<Vec<AvailableModel>, BackendError> {
    let mut models = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut url = url::Url::parse(endpoint).map_err(|_| malformed())?;
        if provider == Provider::Anthropic {
            url.query_pairs_mut().append_pair("limit", "1000");
            if let Some(after) = &after {
                url.query_pairs_mut().append_pair("after_id", after);
            }
        } else if provider == Provider::Gemini {
            url.query_pairs_mut().append_pair("pageSize", "1000");
            if let Some(after) = &after {
                url.query_pairs_mut().append_pair("pageToken", after);
            }
        }
        let mut request = if provider == Provider::Gemini {
            http.get(url).header("x-goog-api-key", key)
        } else {
            http.get(url).bearer_auth(key)
        };
        if provider == Provider::Anthropic {
            request = request.header("anthropic-version", "2026-10-21");
        }
        let response = request
            .send()
            .await
            .map_err(|error| network_failure(&error))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.json::<Value>().await.unwrap_or(Value::Null);
            let code = body
                .pointer("/error/details")
                .and_then(Value::as_array)
                .and_then(|details| {
                    details
                        .iter()
                        .find_map(|item| item.get("reason").and_then(Value::as_str))
                })
                .or_else(|| body.pointer("/error/code").and_then(Value::as_str))
                .or_else(|| body.pointer("/error/type").and_then(Value::as_str))
                .or_else(|| body.pointer("/error/status").and_then(Value::as_str));

            return Err(responses::api_error(Some(status.as_u16()), code));
        }
        let body = response.json::<Value>().await.map_err(|_| malformed())?;
        let list_key = if provider == Provider::Gemini {
            "models"
        } else {
            "data"
        };
        let data = body[list_key].as_array().ok_or_else(malformed)?;
        models.extend(data.iter().filter_map(|model| parse(provider, model)));
        let next_cursor = match provider {
            Provider::Anthropic if body["has_more"] == true => Some(
                body["last_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(malformed)?,
            ),
            Provider::Gemini => body["nextPageToken"]
                .as_str()
                .filter(|token| !token.is_empty()),
            _ => None,
        };
        let Some(cursor) = next_cursor else {
            break;
        };
        if after.as_deref() == Some(cursor) {
            return Err(malformed());
        }
        after = Some(cursor.to_owned());
    }

    Ok(models)
}

fn malformed() -> BackendError {
    failure(
        FailureKind::MalformedResponse,
        "The provider returned an unreadable model catalog. Refresh models and try again.",
    )
}

pub(crate) fn parse(provider: Provider, model: &Value) -> Option<AvailableModel> {
    if provider == Provider::Gemini {
        return parse_gemini(model);
    }

    let id = model["id"].as_str()?;
    if provider == Provider::OpenAi && !chat_model(id) {
        return None;
    }
    let metadata = match provider {
        Provider::Anthropic => ModelMetadata {
            context_window: positive(model.get("max_input_tokens"))
                .and_then(|value| usize::try_from(value).ok()),
            max_output_tokens: positive(model.get("max_tokens")),
            family: model["line"].as_str().map(str::to_owned),
            can_disable_thinking: model
                .pointer("/capabilities/thinking/types/disabled/supported")
                .and_then(Value::as_bool),
            web_search: model
                .pointer("/capabilities/server_tools/web_search/supported")
                .and_then(Value::as_bool),
            effort_levels: model.pointer("/capabilities/effort").map(effort_levels),
        },
        Provider::OpenRouter => ModelMetadata {
            context_window: positive(model.get("context_length"))
                .and_then(|value| usize::try_from(value).ok()),
            max_output_tokens: positive(model.pointer("/top_provider/max_completion_tokens")),
            ..ModelMetadata::default()
        },
        Provider::OpenAi | Provider::ChatGpt | Provider::Gemini => ModelMetadata::default(),
    };

    Some(AvailableModel {
        id: id.to_owned(),
        name: model["display_name"]
            .as_str()
            .or_else(|| model["name"].as_str())
            .unwrap_or(id)
            .to_owned(),
        metadata,
    })
}

fn parse_gemini(model: &Value) -> Option<AvailableModel> {
    let raw_name = model["name"].as_str().map(str::trim).unwrap_or_default();
    let stripped = raw_name.strip_prefix("models/").unwrap_or(raw_name);
    let id = (!stripped.is_empty()).then_some(stripped).or_else(|| {
        model["baseModelId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    })?;

    let supports_generate = model["supportedGenerationMethods"]
        .as_array()
        .is_some_and(|methods| {
            methods
                .iter()
                .any(|method| method.as_str() == Some("generateContent"))
        });
    if !supports_generate || !gemini_chat_model(id) {
        return None;
    }

    let metadata = ModelMetadata {
        context_window: positive(model.get("inputTokenLimit"))
            .and_then(|value| usize::try_from(value).ok()),
        max_output_tokens: positive(model.get("outputTokenLimit")),
        ..ModelMetadata::default()
    };
    let name = model["displayName"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);

    Some(AvailableModel {
        id: id.to_owned(),
        name: name.to_owned(),
        metadata,
    })
}

/// Gemini's Models API includes embeddings, media, audio, and specialized agent endpoints;
/// keep general text/multimodal chat models.
fn gemini_chat_model(id: &str) -> bool {
    let family = id.starts_with("gemini-") || id.starts_with("gemma-4-");
    if !family {
        return false;
    }

    if [
        "nano-banana",
        "computer-use",
        "deep-research",
        "native-audio",
    ]
    .iter()
    .any(|needle| id.contains(needle))
    {
        return false;
    }

    ![
        "tts",
        "image",
        "live",
        "audio",
        "transcribe",
        "robotics",
        "embedding",
        "aqa",
        "veo",
        "lyria",
        "imagen",
        "omni",
        "antigravity",
    ]
    .iter()
    .any(|kind| id.split('-').any(|part| part == *kind))
}

/// The levels Anthropic's `capabilities.effort` marks supported, lightest first.
fn effort_levels(effort: &Value) -> Vec<ReasoningEffort> {
    ReasoningEffort::ALL
        .into_iter()
        .filter(|level| *level != ReasoningEffort::Off)
        .filter(|level| {
            effort
                .pointer(&format!("/{}/supported", reasoning::wire_word(*level)))
                .and_then(Value::as_bool)
                == Some(true)
        })
        .collect()
}

fn positive(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|value| *value > 0)
}

/// OpenAI's Models API has no modality or limits, so restrict it to text model families.
fn chat_model(id: &str) -> bool {
    let base = id
        .strip_prefix("ft:")
        .and_then(|id| id.split(':').next())
        .unwrap_or(id);
    let family = base.starts_with("gpt-")
        || base.starts_with("chatgpt-")
        || ["o1", "o3", "o4"]
            .iter()
            .any(|family| base == *family || base.starts_with(&format!("{family}-")));

    family
        && ![
            "audio",
            "realtime",
            "transcribe",
            "tts",
            "image",
            "moderation",
            "embedding",
            "search",
            "instruct",
        ]
        .iter()
        .any(|kind| base.split('-').any(|part| part == *kind))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn anthropic_catalog_follows_pages_and_keeps_live_limits() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/models", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (page, id) in [(0, "claude-haiku-new"), (1, "claude-fable-new")] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 8192];
                let count = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..count]);
                assert!(request.contains("anthropic-version: 2026-10-21"));
                if page == 1 {
                    assert!(request.contains("after_id=claude-haiku-new"));
                }
                let body = json!({"data":[{"id":id, "max_input_tokens":2_000_000,"max_tokens":256_000}], "has_more":page == 0,"last_id":id}).to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let models = fetch(
            Provider::Anthropic,
            "fixture-key",
            &crate::network::client().unwrap(),
            &endpoint,
        )
        .await
        .unwrap();
        crate::network::join_server(server).await;

        assert_eq!(models.len(), 2);
        assert_eq!(models[1].metadata.max_output_tokens, Some(256_000));
        assert_eq!(models[1].metadata.context_window, Some(2_000_000));
    }

    #[tokio::test]
    async fn gemini_catalog_follows_pages_uses_api_key_header_and_filters_non_chat_models() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1beta/models", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let pages = [
                json!({
                    "models": [
                        {
                            "name": "models/gemini-3.8-flash",
                            "displayName": "Gemini 3.8 Flash",
                            "inputTokenLimit": 1_048_576,
                            "outputTokenLimit": 65_536,
                            "supportedGenerationMethods": ["generateContent", "countTokens"]
                        },
                        {
                            "name": "models/gemini-embedding-001",
                            "displayName": "Gemini Embedding",
                            "supportedGenerationMethods": ["embedContent"]
                        },
                        {
                            "name": "models/gemini-3.8-flash-tts",
                            "displayName": "Gemini 3.8 Flash TTS",
                            "supportedGenerationMethods": ["generateContent"]
                        },
                        {
                            "name": "models/gemini-nano-banana-2.1",
                            "displayName": "Nano Banana 2.1",
                            "supportedGenerationMethods": ["generateContent"]
                        }
                    ],
                    "nextPageToken": "page-2"
                }),
                json!({
                    "models": [
                        {
                            "name": "models/gemini-4-neon",
                            "displayName": "Gemini 4 Neon",
                            "inputTokenLimit": 1_048_576,
                            "outputTokenLimit": 65_536,
                            "supportedGenerationMethods": ["generateContent"]
                        }
                    ]
                }),
            ];

            for (page, body) in pages.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 8192];
                let count = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..count]);
                assert!(request.contains("x-goog-api-key: gemini-fixture-key"));
                assert!(!request.contains("key=gemini-fixture-key"));
                assert!(!request.to_ascii_lowercase().contains("authorization:"));
                if page == 1 {
                    assert!(request.contains("pageToken=page-2"));
                }
                let body = body.to_string();
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let models = fetch(
            Provider::Gemini,
            "gemini-fixture-key",
            &crate::network::client().unwrap(),
            &endpoint,
        )
        .await
        .unwrap();
        crate::network::join_server(server).await;

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-3.8-flash");
        assert_eq!(models[0].name, "Gemini 3.8 Flash");
        assert_eq!(models[0].metadata.context_window, Some(1_048_576));
        assert_eq!(models[0].metadata.max_output_tokens, Some(65_536));
        assert_eq!(models[1].id, "gemini-4-neon");
        assert_eq!(models[1].name, "Gemini 4 Neon");
    }

    #[tokio::test]
    async fn gemini_invalid_key_maps_to_authentication() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1beta/models", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = socket.read(&mut buffer).await.unwrap();
            let body = json!({
                "error": {
                    "code": 400,
                    "message": "API key not valid.",
                    "status": "INVALID_ARGUMENT",
                    "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "API_KEY_INVALID"}]
                }
            })
            .to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let error = fetch(
            Provider::Gemini,
            "bad-key",
            &crate::network::client().unwrap(),
            &endpoint,
        )
        .await
        .unwrap_err();
        crate::network::join_server(server).await;

        assert_eq!(error.kind(), FailureKind::Authentication);
    }

    #[test]
    fn live_limits_and_capabilities_survive_cache_roundtrip() {
        let model = parse(Provider::Anthropic, &json!({"id":"claude-fable-5-2", "display_name":"Fable 5.2", "line":"fable", "max_input_tokens":1000000, "max_tokens":128000, "capabilities":{"thinking":{"types":{"disabled":{"supported":false}}},"server_tools":{"web_search":{"supported":true}},"effort":{"supported":true,"max":{"supported":true},"low":{"supported":true},"medium":{"supported":false},"high":{"supported":true},"xhigh":{"supported":true}}}})).unwrap();
        assert_eq!(model.metadata.context_window, Some(1_000_000));
        assert_eq!(model.metadata.max_output_tokens, Some(128_000));
        assert_eq!(model.metadata.can_disable_thinking, Some(false));
        assert_eq!(model.metadata.web_search, Some(true));
        assert_eq!(
            model.metadata.effort_levels,
            Some(vec![
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ])
        );
        let older = parse(Provider::Anthropic, &json!({"id":"claude-haiku-4-5"})).unwrap();
        assert_eq!(older.metadata.effort_levels, None);
        let saved = serde_json::to_vec(&model).unwrap();
        assert_eq!(
            serde_json::from_slice::<AvailableModel>(&saved).unwrap(),
            model
        );

        let old: AvailableModel =
            serde_json::from_value(json!({"id":"old", "name":"Old"})).unwrap();
        assert_eq!(old.metadata, ModelMetadata::default());

        let router = parse(Provider::OpenRouter, &json!({"id":"vendor/new", "context_length":2000000, "top_provider":{"max_completion_tokens":256000}})).unwrap();
        assert_eq!(router.metadata.context_window, Some(2_000_000));
        assert_eq!(router.metadata.max_output_tokens, Some(256_000));
    }

    #[test]
    fn api_catalog_excludes_non_chat_endpoints_but_keeps_new_text_models() {
        for id in [
            "gpt-6.2-astra",
            "gpt-4.1",
            "o3",
            "o4-mini",
            "ft:gpt-4.1:org:custom",
            "chatgpt-4o-latest",
        ] {
            assert!(chat_model(id), "{id}");
        }
        for id in [
            "text-embedding-3-large",
            "gpt-image-1",
            "gpt-4o-audio-preview",
            "gpt-realtime",
            "gpt-4o-mini-transcribe",
            "gpt-4o-mini-tts",
            "omni-moderation-latest",
            "whisper-1",
            "dall-e-3",
            "babbage-002",
            "gpt-3.5-turbo-instruct",
            "gpt-4o-search-preview",
        ] {
            assert!(!chat_model(id), "{id}");
        }
    }
}
