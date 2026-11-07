use std::time::Duration;

use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;
use halfstep_core::{
    BackendError, ChatRequest, ChatStream, FailureKind, ProviderCode, RequestPurpose, Role,
    StreamEvent, Transport, WebAccess,
};
use serde_json::{Value, json};

use crate::{
    TokenUsage, emit_usage, failure, fast_mode, images, network_failure, unreachable_provider, web,
};

/// Longest silence accepted between stream events; tests wait less.
#[cfg(not(test))]
const IDLE_TIMEOUT: Duration = crate::network::STREAM_IDLE_TIMEOUT;
#[cfg(test)]
const IDLE_TIMEOUT: Duration = Duration::from_millis(300);

pub(crate) fn body(request: &ChatRequest) -> Result<Value, BackendError> {
    images::validate_roles(request)?;
    let instructions = request
        .messages
        .iter()
        .filter(|message| message.role == Role::System)
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut input = Vec::new();
    for message in &request.messages {
        match message.role {
            Role::System => {}
            Role::Assistant => input.push(json!({"role": "assistant", "content": message.content})),
            Role::User if message.images.is_empty() => {
                input.push(json!({"role": "user", "content": message.content}))
            }
            Role::User => {
                let mut content = Vec::new();
                if !message.content.trim().is_empty() {
                    content.push(json!({"type": "input_text", "text": message.content}));
                }
                for attachment in &message.images {
                    content.push(images::responses_part(attachment)?);
                }
                input.push(json!({"role": "user", "content": content}));
            }
        }
    }
    let mut body = json!({
        "model": request.selection.model,
        "input": input,
        "store": false,
        "stream": true,
    });
    if !instructions.is_empty() {
        body["instructions"] = instructions.into();
    }

    if request.purpose == RequestPurpose::Reply && request.web == WebAccess::Search {
        body["tools"] = json!([web::openai_tool()]);
    }

    if let Some(fields) = fast_mode::request_fields(request)
        && let Some(body) = body.as_object_mut()
    {
        body.extend(fields);
    }

    Ok(body)
}

pub(crate) async fn stream(
    http: &reqwest::Client,
    endpoint: &str,
    access_token: &str,
    request: &ChatRequest,
) -> Result<ChatStream, BackendError> {
    stream_body(http, endpoint, access_token, body(request)?).await
}

/// Sends a prepared request body; see [`body`].
pub(crate) async fn stream_body(
    http: &reqwest::Client,
    endpoint: &str,
    access_token: &str,
    body: Value,
) -> Result<ChatStream, BackendError> {
    let sent = http
        .post(endpoint)
        .bearer_auth(access_token)
        .json(&body)
        .send();
    let response = tokio::time::timeout(IDLE_TIMEOUT, sent)
        .await
        .map_err(|_| unreachable_provider(Transport::Timeout))?
        .map_err(|error| network_failure(&error))?;
    let status = response.status();
    if !status.is_success() {
        let body = tokio::time::timeout(IDLE_TIMEOUT, response.json::<Value>())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Value::Null);

        return Err(api_error(
            Some(status.as_u16()),
            body.pointer("/error/code").and_then(Value::as_str),
        ));
    }

    let mut events = response.bytes_stream().eventsource();

    Ok(Box::pin(async_stream::try_stream! {
        let mut completed = false;
        let mut wrote_text = false;
        let mut after_web_step = false;
        loop {
            let next = tokio::time::timeout(IDLE_TIMEOUT, events.next())
                .await
                .map_err(|_| unreachable_provider(Transport::Timeout))?;
            let Some(event) = next else {
                break;
            };
            let event = event.map_err(|error| match error {
                EventStreamError::Transport(error) => network_failure(&error),
                EventStreamError::Utf8(_) | EventStreamError::Parser(_) => {
                    unreachable_provider(Transport::Decode)
                }
            })?;
            if event.data == "[DONE]" {
                break;
            }

            let value: Value = serde_json::from_str(&event.data).map_err(|error| {
                failure(
                    FailureKind::MalformedResponse,
                    "ChatGPT returned an unreadable stream event. Try again.",
                )
                .with_json(&error)
            })?;
            if let Some(event) = decode_event(&value)? {
                completed = matches!(event, StreamEvent::Completed { .. });
                match &event {
                    StreamEvent::Web(_) => after_web_step = true,
                    StreamEvent::TextDelta(text) if !text.is_empty() => {
                        // Text resuming after a web step starts a new paragraph.
                        if after_web_step && wrote_text {
                            yield StreamEvent::TextDelta("\n\n".into());
                        }

                        after_web_step = false;
                        wrote_text = true;
                    }
                    _ => {}
                }
                yield event;
                if completed {
                    break;
                }
            }
        }

        if !completed {
            Err(failure(
                FailureKind::IncompleteResponse,
                "ChatGPT's stream ended before completion. Try again.",
            ))?;
        }
    }))
}

fn decode_event(value: &Value) -> Result<Option<StreamEvent>, BackendError> {
    match value.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta" | "response.refusal.delta") => {
            let delta = value.get("delta").and_then(Value::as_str).ok_or_else(|| {
                failure(
                    FailureKind::MalformedResponse,
                    "ChatGPT returned a malformed text event.",
                )
            })?;

            Ok(Some(StreamEvent::TextDelta(delta.to_owned())))
        }
        Some("response.output_item.added" | "response.output_item.done") => Ok(value
            .get("item")
            .and_then(web::activity)
            .map(StreamEvent::Web)),
        Some("response.output_text.annotation.added") => {
            let Some(annotation) = value
                .get("annotation")
                .filter(|annotation| annotation["type"] == "url_citation")
            else {
                return Ok(None);
            };
            let text = |key| annotation.get(key).and_then(Value::as_str);

            Ok(text("url")
                .and_then(|url| web::source(url, text("title")))
                .map(StreamEvent::Cited))
        }
        Some("response.completed") => {
            let count = |pointer| value.pointer(pointer).and_then(Value::as_u64);
            emit_usage(TokenUsage {
                input: count("/response/usage/input_tokens"),
                cached_input: count("/response/usage/input_tokens_details/cached_tokens"),
                cache_writes: None,
                output: count("/response/usage/output_tokens"),
            });

            Ok(Some(StreamEvent::Completed {
                finish_reason: Some("completed".into()),
            }))
        }
        Some("response.failed" | "error") => Err(api_error(
            None,
            value
                .pointer("/response/error/code")
                .or_else(|| value.pointer("/error/code"))
                .or_else(|| value.get("code"))
                .and_then(Value::as_str),
        )),
        Some("response.incomplete") => Err(failure(
            FailureKind::IncompleteResponse,
            "ChatGPT stopped before completing this reply. Try again.",
        )),
        _ => Ok(None),
    }
}

/// Maps a provider rejection to Halfstep's wording, retryable for timeouts, limits, and 5xx.
///
/// Only the status and an allowlisted code are kept; response bodies can echo credentials
/// or prompts.
pub(crate) fn api_error(status: Option<u16>, code: Option<&str>) -> BackendError {
    let error = classify(status, code);

    if matches!(status, Some(408 | 429 | 500..=599)) {
        return error.retryable();
    }

    error
}

/// Maps a provider rejection without deciding whether it may be retried.
pub(crate) fn classify(status: Option<u16>, code: Option<&str>) -> BackendError {
    use ProviderCode::*;

    let (kind, message) = match code.map(ProviderCode::classify) {
        Some(SubscriptionSharingUserNotEligible) => (
            FailureKind::Permission,
            "ChatGPT plan usage is unavailable for this account or workspace. Choose another ChatGPT account or explicitly configure an API provider.",
        ),
        Some(SubscriptionSharingUsageLimitExceeded) => (
            FailureKind::UsageLimit,
            "ChatGPT plan usage is at its limit. Open Manage usage in Connections, or try again after the limit resets.",
        ),
        Some(SubscriptionSharingUsageUnavailable) => (
            FailureKind::ProviderUnavailable,
            "ChatGPT plan usage is temporarily unavailable. Open Manage usage in Connections and try again later.",
        ),
        Some(SubscriptionSharingUnsupportedCapability | SubscriptionSharingRouteNotSupported) => (
            FailureKind::ModelUnavailable,
            "This model or request is not supported by ChatGPT plan usage. Select another available model.",
        ),
        Some(ChatpassScopeNotAuthorized | ChatpassInvalidAuthorizationContext) => (
            FailureKind::Permission,
            "ChatGPT plan usage is not enabled for this connection. Continue with ChatGPT again and grant plan access.",
        ),
        Some(
            InvalidGrant
            | InvalidRefreshToken
            | TokenExpired
            | RefreshTokenExpired
            | RefreshTokenInvalidated
            | RefreshTokenReused
            | SubscriptionSharingInvalidUser,
        ) => (
            FailureKind::Authentication,
            "This ChatGPT session has expired or was disconnected. Continue with ChatGPT again.",
        ),
        _ => match status {
            Some(401) => (
                FailureKind::Authentication,
                "The provider rejected these credentials. Reconnect or save a valid API key.",
            ),
            Some(403) => (
                FailureKind::Permission,
                "This connection cannot access the selected model. Check access or select another model.",
            ),
            Some(404) => (
                FailureKind::ModelUnavailable,
                "The selected model is unavailable. Refresh the model list and select another model.",
            ),
            Some(429) => (
                FailureKind::UsageLimit,
                "The provider's usage or rate limit was reached. Check usage and try again later.",
            ),
            Some(400 | 422) => (
                FailureKind::InvalidRequest,
                "The provider rejected this request. Check the selected model and try again.",
            ),
            Some(500..=599) => (
                FailureKind::ProviderUnavailable,
                "The provider is temporarily unavailable. Try again later.",
            ),
            _ => (
                FailureKind::Other,
                "The provider could not complete this reply. Check your connection and model access before trying again.",
            ),
        },
    };
    let mut error = failure(kind, message);

    if let Some(status) = status {
        error = error.with_http_status(status);
    }

    if let Some(code) = code {
        error = error.with_provider_code(code);
    }

    error
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use halfstep_core::{ContextMessage, ModelSelection, Provider};

    pub(crate) fn request() -> ChatRequest {
        ChatRequest {
            session_id: serde_json::from_value(json!(uuid::Uuid::new_v4())).unwrap(),
            run_id: serde_json::from_value(json!(uuid::Uuid::new_v4())).unwrap(),
            selection: ModelSelection {
                provider: Provider::ChatGpt,
                model: "account-model".into(),
                account_id: Some("test-account".into()),
                display_name: Some("Friendly model display name".into()),
            },
            messages: vec![
                ContextMessage {
                    role: Role::System,
                    content: "Be concise".into(),
                    images: Vec::new(),
                },
                ContextMessage {
                    role: Role::User,
                    content: "First question".into(),
                    images: Vec::new(),
                },
                ContextMessage {
                    role: Role::Assistant,
                    content: "Prior answer".into(),
                    images: Vec::new(),
                },
                ContextMessage {
                    role: Role::User,
                    content: "Follow-up".into(),
                    images: Vec::new(),
                },
            ],
            purpose: halfstep_core::RequestPurpose::Reply,
            web: halfstep_core::WebAccess::Off,
            speed: halfstep_core::Speed::Standard,
        }
    }

    #[test]
    fn stateless_request_replays_history_without_unsupported_fields() {
        let body = body(&request()).unwrap();

        assert_eq!(
            body,
            json!({
                "model": "account-model", "instructions": "Be concise", "store": false, "stream": true,
                "input": [
                    {"role":"user", "content":"First question"},
                    {"role":"assistant", "content":"Prior answer"},
                    {"role":"user", "content":"Follow-up"}
                ]
            })
        );
    }

    #[test]
    fn image_content_survives_followup_history_and_allows_image_only_input() {
        let mut input = request();
        let image = images::tests::fixture();
        let url = images::data_url(&image).unwrap();
        input.messages[1].images.push(image);

        let followup = body(&input).unwrap();

        assert_eq!(
            followup["input"][0],
            json!({
                "role": "user", "content": [
                    {"type": "input_text", "text": "First question"},
                    {"type": "input_image", "image_url": url}
                ]
            })
        );
        assert_eq!(followup["input"][1]["content"], "Prior answer");
        assert_eq!(followup["input"][2]["content"], "Follow-up");

        input.messages.truncate(2);
        input.messages[1].content.clear();
        let first = body(&input).unwrap();

        assert_eq!(
            first["input"][0]["content"],
            json!([
                {"type": "input_image", "image_url": url}
            ])
        );
    }

    #[test]
    fn unsupported_image_roles_fail_instead_of_losing_attachments() {
        for role in [Role::System, Role::Assistant] {
            let mut input = request();
            input.messages[1].role = role;
            input.messages[1].images.push(images::tests::fixture());

            let error = body(&input).unwrap_err();

            assert_eq!(error.kind(), FailureKind::InvalidRequest);
            assert!(!format!("{error} {error:?}").contains("data:image"));
        }
    }

    #[test]
    fn decode_event_maps_text_refusals_and_terminal_events() {
        assert_eq!(
            decode_event(&json!({"type":"response.output_text.delta", "delta":"partial"})).unwrap(),
            Some(StreamEvent::TextDelta("partial".into()))
        );
        assert_eq!(
            decode_event(
                &json!({"type":"response.refusal.delta", "delta":"I cannot help with that request."})
            )
            .unwrap(),
            Some(StreamEvent::TextDelta(
                "I cannot help with that request.".into()
            )),
            "refusals show as text before the stream ends"
        );
        assert!(matches!(
            decode_event(&json!({"type":"response.completed"})).unwrap(),
            Some(StreamEvent::Completed { .. })
        ));

        let error = decode_event(&json!({"type":"response.failed", "response":{"error":{"code":"subscription_sharing_usage_limit_exceeded", "message":"secret-echo"}}})).unwrap_err();

        assert!(error.message().contains("Manage usage"));
        assert!(!format!("{error} {error:?}").contains("secret-echo"));
        assert_eq!(error.kind(), FailureKind::UsageLimit);
        assert!(decode_event(&json!({"type":"response.incomplete"})).is_err());
    }

    #[tokio::test]
    async fn actual_http_stream_requires_completed_and_keeps_late_usage_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for terminal in [
            "",
            "data: {\"type\":\"response.completed\"}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"subscription_sharing_usage_limit_exceeded\"}}}\n\n",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
            let response_body = format!(
                "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}}\n\n{terminal}"
            );
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0; 1024];
                loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(count, 0);
                    buffer.extend_from_slice(&chunk[..count]);
                    if let Some(boundary) =
                        buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&buffer[..boundary]);
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length: ")
                                    .map(str::to_owned)
                            })
                            .unwrap()
                            .parse()
                            .unwrap();
                        if buffer.len() >= boundary + 4 + length {
                            let request: Value = serde_json::from_slice(
                                &buffer[boundary + 4..boundary + 4 + length],
                            )
                            .unwrap();
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                                response_body.len()
                            );
                            socket.write_all(response.as_bytes()).await.unwrap();

                            return request;
                        }
                    }
                }
            });
            let events = stream(
                &crate::network::client().unwrap(),
                &endpoint,
                "fake-token",
                &request(),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
            let sent = server.await.unwrap();

            assert_eq!(sent, body(&request()).unwrap());
            assert!(
                matches!(events.first(), Some(Ok(StreamEvent::TextDelta(text))) if text == "partial")
            );
            if terminal.contains("response.completed") {
                assert!(matches!(
                    events.last(),
                    Some(Ok(StreamEvent::Completed { .. }))
                ));
            } else {
                assert!(events.last().unwrap().is_err());
                assert!(
                    !events
                        .iter()
                        .any(|event| matches!(event, Ok(StreamEvent::Completed { .. })))
                );
            }
            if terminal.contains("usage_limit") {
                assert!(
                    events
                        .last()
                        .unwrap()
                        .as_ref()
                        .unwrap_err()
                        .message()
                        .contains("Manage usage")
                );
            }
        }
    }

    #[tokio::test]
    async fn a_stream_that_falls_silent_fails_with_a_retryable_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut chunk = [0; 4096];
            let _ = socket.read(&mut chunk).await;
            let event = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n";
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
                event.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            // Holds the connection open without another event.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let events = tokio::time::timeout(Duration::from_secs(5), async {
            stream(
                &crate::network::stream_client().unwrap(),
                &endpoint,
                "fake-token",
                &request(),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
        })
        .await
        .expect("the idle limit ends the stream");
        server.abort();

        assert!(
            matches!(events.first(), Some(Ok(StreamEvent::TextDelta(text))) if text == "partial")
        );
        let error = events.last().unwrap().as_ref().unwrap_err();
        assert_eq!(error.kind(), FailureKind::Network);
        assert_eq!(error.diagnostic().transport, Some(Transport::Timeout));
        assert!(error.is_retryable());
    }

    /// Serves one canned HTTP reply on loopback and returns its endpoint.
    async fn serve_once(status: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut chunk = [0; 4096];
            let _ = socket.read(&mut chunk).await;
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Echo: Bearer fake-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        });

        endpoint
    }

    fn assert_redacted(error: &BackendError) {
        let rendered = format!("{error} {error:?} {}", error.diagnostic());

        for marker in [
            "secret",
            "private",
            "fake-token",
            "127.0.0.1",
            "/v1/responses",
        ] {
            assert!(!rendered.contains(marker), "{marker} leaked: {rendered}");
        }
    }

    #[tokio::test]
    async fn rejected_requests_keep_status_and_allowlisted_code_but_never_the_body() {
        for (status, body, kind, retryable, code) in [
            (
                "401 Unauthorized",
                r#"{"error":{"code":"sk-secret-marker","message":"private prompt, Bearer fake-token"}}"#,
                FailureKind::Authentication,
                false,
                ProviderCode::Unrecognized,
            ),
            (
                "429 Too Many Requests",
                r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"private"}}"#,
                FailureKind::UsageLimit,
                true,
                ProviderCode::SubscriptionSharingUsageLimitExceeded,
            ),
        ] {
            let endpoint = serve_once(status, body).await;
            let Err(error) = stream(
                &crate::network::client().unwrap(),
                &endpoint,
                "fake-token",
                &request(),
            )
            .await
            else {
                panic!("{status} must fail");
            };

            assert_eq!(error.kind(), kind);
            assert_eq!(error.is_retryable(), retryable);
            assert_eq!(
                error.diagnostic().http_status,
                Some(status[..3].parse().unwrap())
            );
            assert_eq!(error.diagnostic().provider_code, Some(code));
            assert_redacted(&error);
        }
    }

    #[tokio::test]
    async fn unreadable_events_and_unreachable_hosts_are_classified_without_their_text() {
        let endpoint = serve_once("200 OK", "data: {\"type\": private-secret-text\n\n").await;
        let events = stream(
            &crate::network::client().unwrap(),
            &endpoint,
            "fake-token",
            &request(),
        )
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
        let error = events[0].as_ref().unwrap_err();
        assert_eq!(error.kind(), FailureKind::MalformedResponse);
        assert!(error.diagnostic().json.is_some());
        assert_redacted(error);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        drop(listener);
        let Err(error) = stream(
            &crate::network::client().unwrap(),
            &closed,
            "fake-token",
            &request(),
        )
        .await
        else {
            panic!("a closed port must fail");
        };
        assert_eq!(error.kind(), FailureKind::Network);
        assert_eq!(error.diagnostic().transport, Some(Transport::Connect));
        assert!(error.is_retryable());
        assert_redacted(&error);
    }

    #[test]
    fn provider_messages_never_claim_a_partial_reply_was_saved() {
        let failures = [
            api_error(None, None),
            api_error(Some(418), Some("unknown")),
            decode_event(&json!({"type":"response.incomplete"})).unwrap_err(),
        ];

        for error in failures {
            assert!(
                !error.message().contains("partial"),
                "only the engine knows whether text arrived: {error}"
            );
        }
    }

    #[test]
    fn web_search_is_attached_only_to_replies_that_allow_it() {
        let mut input = request();
        assert!(body(&input).unwrap().get("tools").is_none());

        input.web = WebAccess::Search;
        assert_eq!(
            body(&input).unwrap()["tools"],
            json!([{"type": "web_search"}])
        );

        for purpose in [
            RequestPurpose::Summary,
            RequestPurpose::Suggestion,
            RequestPurpose::Title,
        ] {
            input.purpose = purpose;

            assert!(body(&input).unwrap().get("tools").is_none());
        }
    }

    #[test]
    fn fast_plan_replies_ask_for_the_priority_tier() {
        let mut input = request();
        input.selection.model = "gpt-6.1-sol".into();
        assert!(body(&input).unwrap().get("service_tier").is_none());

        input.speed = halfstep_core::Speed::Fast;
        assert_eq!(body(&input).unwrap()["service_tier"], "priority");

        input.selection.model = "account-model".into();
        assert!(
            body(&input).unwrap().get("service_tier").is_none(),
            "a model without fast mode keeps the standard tier"
        );
    }

    #[tokio::test]
    async fn search_steps_and_citations_stream_beside_the_text() {
        let endpoint = serve_once(
            "200 OK",
            concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Let me check.\"}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"in_progress\"}}\n\n",
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"completed\",\"action\":{\"type\":\"open_page\",\"url\":\"https://example.com/notes\"}}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"It shipped.\"}\n\n",
                "data: {\"type\":\"response.output_text.annotation.added\",\"annotation\":{\"type\":\"url_citation\",\"url\":\"https://example.com/notes\",\"title\":\"Notes\",\"start_index\":0,\"end_index\":11}}\n\n",
                "data: {\"type\":\"response.output_text.annotation.added\",\"annotation\":{\"type\":\"file_citation\",\"file_id\":\"file_1\"}}\n\n",
                "data: {\"type\":\"response.completed\"}\n\n",
            ),
        )
        .await;
        let mut input = request();
        input.web = WebAccess::Search;

        let events: Vec<_> = stream(
            &crate::network::client().unwrap(),
            &endpoint,
            "fake-token",
            &input,
        )
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;

        assert_eq!(
            events,
            [
                StreamEvent::TextDelta("Let me check.".into()),
                StreamEvent::Web(halfstep_core::WebActivity::Searching { query: None }),
                StreamEvent::Web(halfstep_core::WebActivity::Reading {
                    url: "https://example.com/notes".into()
                }),
                StreamEvent::TextDelta("\n\n".into()),
                StreamEvent::TextDelta("It shipped.".into()),
                StreamEvent::Cited(halfstep_core::WebSource {
                    url: "https://example.com/notes".into(),
                    title: Some("Notes".into()),
                }),
                StreamEvent::Completed {
                    finish_reason: Some("completed".into())
                },
            ]
        );
    }
}
