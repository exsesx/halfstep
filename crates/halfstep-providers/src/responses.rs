use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;
use halfstep_core::{
    BackendError, ChatRequest, ChatStream, FailureKind, ProviderCode, RequestPurpose, Role,
    StreamEvent, Transport, WebAccess,
};
use serde_json::{Value, json};

use crate::{
    ModelMetadata, TokenUsage, emit_usage, failure, fast_mode, images, network_failure, reasoning,
    unreachable_provider, web,
};

/// Longest silence accepted between stream events; tests wait less.
#[cfg(not(test))]
const IDLE_TIMEOUT: Duration = crate::network::STREAM_IDLE_TIMEOUT;
#[cfg(test)]
const IDLE_TIMEOUT: Duration = Duration::from_millis(300);

/// Most bytes received while no stream event has finished; a full reply's
/// `response.completed` stays far below it. Tests use less.
#[cfg(not(test))]
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
#[cfg(test)]
const MAX_EVENT_BYTES: usize = 64 * 1024;

pub(crate) fn body(request: &ChatRequest) -> Result<Value, BackendError> {
    images::validate_roles(request)?;
    let instructions = request
        .messages
        .iter()
        .take_while(|message| message.role == Role::System)
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut input = Vec::new();
    for message in request
        .messages
        .iter()
        .skip_while(|message| message.role == Role::System)
    {
        match message.role {
            Role::System => input.push(json!({"role": "developer", "content": message.content})),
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

/// [`body`] with the thinking effort a reply chose, when its model accepts it.
pub(crate) fn reply_body(
    request: &ChatRequest,
    metadata: &ModelMetadata,
) -> Result<Value, BackendError> {
    let mut body = body(request)?;

    if let Some(effort) = reasoning::reply_reasoning(request, metadata) {
        body["reasoning"] = json!({ "effort": reasoning::wire_word(effort) });
    }

    Ok(body)
}

#[cfg(test)]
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

        return Err(api_error_detail(Some(status.as_u16()), &body["error"]));
    }

    let mut bytes = response.bytes_stream();
    let unparsed = Arc::new(AtomicUsize::new(0));
    let received = Arc::clone(&unparsed);
    let timed = async_stream::try_stream! {
        let sleep = tokio::time::sleep(IDLE_TIMEOUT);
        tokio::pin!(sleep);
        loop {
            sleep.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
            let next = tokio::select! {
                chunk = bytes.next() => Ok(chunk),
                () = &mut sleep => Err(unreachable_provider(Transport::Timeout)),
            }?;
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.map_err(|error| network_failure(&error))?;
            if received.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len() > MAX_EVENT_BYTES {
                Err(failure(
                    FailureKind::MalformedResponse,
                    "ChatGPT sent a stream event that is too large. Try again.",
                ))?;
            }
            yield chunk;
        }
    };
    let mut events = Box::pin(timed.eventsource());

    Ok(web::paragraphs(Box::pin(async_stream::try_stream! {
        let mut completed = false;
        loop {
            let next = events.next().await;
            unparsed.store(0, Ordering::Relaxed);
            let Some(event) = next else {
                break;
            };
            let event = event.map_err(|error| match error {
                EventStreamError::Transport(error) => error,
                EventStreamError::Utf8(_) | EventStreamError::Parser(_) => {
                    unreachable_provider(Transport::Decode)
                }
            })?;
            if event.data == "[DONE]" {
                break;
            }

            if let Some(event) = decode_event_str(&event.data)? {
                completed = matches!(event, StreamEvent::Completed { .. });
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
    })))
}

#[derive(serde::Deserialize)]
struct SseEnvelope<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    delta: Option<String>,
    response: Option<CompletedResponse>,
}

#[derive(serde::Deserialize)]
struct CompletedResponse {
    usage: Option<CompletedUsage>,
}

#[derive(serde::Deserialize)]
struct CompletedUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    input_tokens_details: Option<CompletedUsageDetails>,
}

#[derive(serde::Deserialize)]
struct CompletedUsageDetails {
    cached_tokens: Option<u64>,
}

fn decode_event_str(raw: &str) -> Result<Option<StreamEvent>, BackendError> {
    let parse_error = |error: serde_json::Error| {
        failure(
            FailureKind::MalformedResponse,
            "ChatGPT returned an unreadable stream event. Try again.",
        )
        .with_json(&error)
    };
    let envelope: SseEnvelope<'_> = serde_json::from_str(raw).map_err(parse_error)?;

    match envelope.kind.as_deref() {
        Some("response.output_text.delta" | "response.refusal.delta") => {
            let delta = envelope.delta.ok_or_else(|| {
                failure(
                    FailureKind::MalformedResponse,
                    "ChatGPT returned a malformed text event.",
                )
            })?;

            Ok(Some(StreamEvent::TextDelta(delta)))
        }
        Some("response.completed") => {
            let usage = envelope.response.and_then(|response| response.usage);
            emit_usage(TokenUsage {
                input: usage.as_ref().and_then(|u| u.input_tokens),
                cached_input: usage
                    .as_ref()
                    .and_then(|u| u.input_tokens_details.as_ref())
                    .and_then(|details| details.cached_tokens),
                cache_writes: None,
                output: usage.as_ref().and_then(|u| u.output_tokens),
            });

            Ok(Some(StreamEvent::Completed {
                finish_reason: Some("completed".into()),
            }))
        }
        Some("response.incomplete") => Err(failure(
            FailureKind::IncompleteResponse,
            "ChatGPT stopped before completing this reply. Try again.",
        )),
        Some(
            "response.output_item.added"
            | "response.output_item.done"
            | "response.output_text.annotation.added"
            | "response.failed"
            | "error",
        ) => {
            let value: Value = serde_json::from_str(raw).map_err(parse_error)?;
            decode_event(&value)
        }
        _ => Ok(None),
    }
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
        Some("response.failed" | "error") => Err(api_error_detail(
            None,
            value
                .pointer("/response/error")
                .or_else(|| value.get("error"))
                .unwrap_or(value),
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

    if matches!(status, Some(408 | 429 | 500..=599))
        || matches!(
            code,
            Some(
                "overloaded_error"
                    | "rate_limit_error"
                    | "rate_limit_exceeded"
                    | "server_error"
                    | "RESOURCE_EXHAUSTED"
                    | "UNAVAILABLE"
                    | "INTERNAL"
                    | "DEADLINE_EXCEEDED"
                    | "subscription_sharing_usage_unavailable"
                    | "subscription_sharing_user_unavailable"
                    | "subscription_sharing_usage_limit_exceeded"
            )
        )
    {
        return error.retryable();
    }

    error
}

fn api_error_detail(status: Option<u16>, detail: &Value) -> BackendError {
    let code = detail["code"].as_str().or_else(|| detail["type"].as_str());
    if code != Some("subscription_sharing_unsupported_capability") {
        return api_error(status, code);
    }
    let param = detail["param"]
        .as_str()
        .unwrap_or_default()
        .split(['[', '.'])
        .next()
        .unwrap_or_default();
    let message = match param {
        "tools" => {
            "Web search isn't available for this model on your ChatGPT plan. Turn off web search and try again."
        }
        "service_tier" => {
            "Fast mode isn't available for this model on your ChatGPT plan. Turn off fast mode and try again."
        }
        "model" => {
            "This model isn't available on your ChatGPT plan. Select another available model."
        }
        "input" => {
            "This input isn't supported on your ChatGPT plan. Remove unsupported attachments or choose a compatible model."
        }
        _ => return api_error(status, code),
    };
    let mut error =
        failure(FailureKind::ModelUnavailable, message).with_provider_code(code.unwrap());
    if let Some(status) = status {
        error = error.with_http_status(status);
    }

    error
}

/// Maps a provider rejection without deciding whether it may be retried.
pub(crate) fn classify(status: Option<u16>, code: Option<&str>) -> BackendError {
    use ProviderCode::*;

    let (kind, message) = match code {
        Some("API_KEY_INVALID" | "UNAUTHENTICATED") => (
            FailureKind::Authentication,
            "The provider rejected these credentials. Reconnect or save a valid API key.",
        ),
        Some("PERMISSION_DENIED") => (
            FailureKind::Permission,
            "This connection cannot access the selected model. Check access or select another model.",
        ),
        Some("model_not_found" | "model_not_available" | "NOT_FOUND") => (
            FailureKind::ModelUnavailable,
            "The selected model is unavailable. Refresh models or select another model.",
        ),
        Some(
            "overloaded_error"
            | "server_error"
            | "UNAVAILABLE"
            | "INTERNAL"
            | "DEADLINE_EXCEEDED"
            | "subscription_sharing_user_unavailable",
        ) => (
            FailureKind::ProviderUnavailable,
            "The provider is temporarily unavailable. Try again later.",
        ),
        Some(
            "rate_limit_error"
            | "rate_limit_exceeded"
            | "insufficient_quota"
            | "billing_error"
            | "RESOURCE_EXHAUSTED",
        ) => (
            FailureKind::UsageLimit,
            "The provider's usage or rate limit was reached. Check usage and billing before trying again.",
        ),
        Some("context_length_exceeded") => (
            FailureKind::InvalidRequest,
            "This conversation exceeds the model's context window. Compact it or start a new chat.",
        ),
        Some("subscription_sharing_invalid_user") => (
            FailureKind::Authentication,
            "ChatGPT could not validate this account's subscriber context. Check the selected account and try again later.",
        ),
        _ => match code.map(ProviderCode::classify) {
            Some(SubscriptionSharingUserNotEligible) => (
                FailureKind::Permission,
                "ChatGPT plan usage is unavailable for this account or workspace. Choose another ChatGPT account or explicitly configure an API provider.",
            ),
            Some(SubscriptionSharingUsageLimitExceeded) => (
                FailureKind::UsageLimit,
                "ChatGPT plan usage is at its limit. Open Manage usage in Providers, or try again after the limit resets.",
            ),
            Some(SubscriptionSharingUsageUnavailable) => (
                FailureKind::ProviderUnavailable,
                "ChatGPT plan usage is temporarily unavailable. Open Manage usage in Providers and try again later.",
            ),
            Some(
                SubscriptionSharingUnsupportedCapability | SubscriptionSharingRouteNotSupported,
            ) => (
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
                | RefreshTokenReused,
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
                Some(402 | 429) => (
                    FailureKind::UsageLimit,
                    "The provider's usage or rate limit was reached. Check usage and try again later.",
                ),
                Some(413) => (
                    FailureKind::InvalidRequest,
                    "This request is too large. Remove attachments or shorten the conversation and try again.",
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
            effort: None,
            credential_id: None,
        }
    }

    #[test]
    fn chatgpt_replies_spell_their_effort_for_the_responses_api() {
        use halfstep_core::ReasoningEffort;

        let metadata = ModelMetadata::default();
        let mut request = request();
        request.selection.model = "gpt-6.1-sol".into();
        let plain = reply_body(&request, &metadata).unwrap();
        let today = body(&request).unwrap();

        request.effort = Some(ReasoningEffort::Low);
        let low = reply_body(&request, &metadata).unwrap();
        let unsupported = {
            let mut request = request.clone();
            request.effort = Some(ReasoningEffort::Off);
            reply_body(&request, &metadata).unwrap()
        };

        request.selection.model = "gpt-6-luna".into();
        request.effort = Some(ReasoningEffort::Off);
        let off = reply_body(&request, &metadata).unwrap();

        request.purpose = halfstep_core::RequestPurpose::Summary;
        let summary = reply_body(&request, &metadata).unwrap();

        assert_eq!(plain, today);
        assert!(plain.get("reasoning").is_none());
        assert_eq!(low["reasoning"], json!({"effort": "low"}));
        assert!(
            unsupported.get("reasoning").is_none(),
            "gpt-6.1-sol cannot turn thinking off"
        );
        assert_eq!(off["reasoning"], json!({"effort": "none"}));
        assert!(summary.get("reasoning").is_none());
    }

    #[test]
    fn resume_instructions_keep_their_position_after_the_partial_answer() {
        let mut request = request();
        request.messages.push(ContextMessage {
            role: Role::Assistant,
            content: "partial".into(),
            images: vec![],
        });
        request.messages.push(ContextMessage {
            role: Role::System,
            content: "resume".into(),
            images: vec![],
        });
        let body = body(&request).unwrap();

        assert_eq!(body["instructions"], "Be concise");
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            input.last().unwrap(),
            &json!({"role":"developer", "content":"resume"})
        );
        assert_eq!(input[input.len() - 2]["content"], "partial");
    }

    #[test]
    fn status_and_allowlisted_codes_classify_recovery_without_echoing_messages() {
        for (status, code, kind, retryable) in [
            (Some(402), None, FailureKind::UsageLimit, false),
            (Some(413), None, FailureKind::InvalidRequest, false),
            (
                None,
                Some("overloaded_error"),
                FailureKind::ProviderUnavailable,
                true,
            ),
            (
                None,
                Some("server_error"),
                FailureKind::ProviderUnavailable,
                true,
            ),
            (
                None,
                Some("rate_limit_error"),
                FailureKind::UsageLimit,
                true,
            ),
            (
                None,
                Some("rate_limit_exceeded"),
                FailureKind::UsageLimit,
                true,
            ),
            (
                None,
                Some("insufficient_quota"),
                FailureKind::UsageLimit,
                false,
            ),
            (None, Some("billing_error"), FailureKind::UsageLimit, false),
            (
                Some(400),
                Some("context_length_exceeded"),
                FailureKind::InvalidRequest,
                false,
            ),
            (
                None,
                Some("context_length_exceeded"),
                FailureKind::InvalidRequest,
                false,
            ),
            (
                None,
                Some("subscription_sharing_user_unavailable"),
                FailureKind::ProviderUnavailable,
                true,
            ),
            (
                None,
                Some("subscription_sharing_usage_unavailable"),
                FailureKind::ProviderUnavailable,
                true,
            ),
            (
                Some(401),
                Some("subscription_sharing_invalid_user"),
                FailureKind::Authentication,
                false,
            ),
        ] {
            let error = api_error(status, code);
            assert_eq!(error.kind(), kind, "{code:?}");
            assert_eq!(error.is_retryable(), retryable, "{code:?}");
            if code == Some("subscription_sharing_invalid_user") {
                assert!(!error.message().contains("sign in"));
            }
        }
        assert!(api_error(Some(413), None).message().contains("large"));
        assert!(
            api_error(Some(400), Some("context_length_exceeded"))
                .message()
                .contains("context window")
        );
    }

    #[test]
    fn unsupported_capabilities_name_the_rejected_parameter_in_http_and_stream_errors() {
        for (param, expected) in [
            ("tools[0]", "Web search"),
            ("service_tier", "Fast mode"),
            ("model", "model"),
            ("input[1].content", "input"),
        ] {
            let detail = json!({"code":"subscription_sharing_unsupported_capability", "param":param, "message":"secret-echo"});
            for error in [
                api_error_detail(Some(400), &detail),
                decode_event(&json!({"type":"response.failed", "response":{"error":detail}}))
                    .unwrap_err(),
            ] {
                assert!(error.message().contains(expected));
                assert!(!error.is_retryable());
                assert!(!format!("{error:?}").contains("secret-echo"));
            }
        }
    }

    #[tokio::test]
    async fn keepalive_bytes_and_split_utf8_do_not_timeout_or_corrupt_text() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 8192];
            assert!(socket.read(&mut buffer).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
            for _ in 0..6 {
                socket.write_all(b": keepalive\n\n").await.unwrap();
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            let event = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Привіт\"}\n\n";
            let split = event.find('П').unwrap() + 1;
            socket.write_all(&event.as_bytes()[..split]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            socket.write_all(&event.as_bytes()[split..]).await.unwrap();
            socket
                .write_all(b"data: {\"type\":\"response.completed\"}\n\n")
                .await
                .unwrap();
        });
        let events = stream(
            &crate::network::stream_client().unwrap(),
            &endpoint,
            "test",
            &request(),
        )
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
        crate::network::join_server(server).await;

        assert_eq!(
            events[0].as_ref().unwrap(),
            &StreamEvent::TextDelta("Привіт".into())
        );
        assert!(matches!(
            events.last(),
            Some(Ok(StreamEvent::Completed { .. }))
        ));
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
            let sent = crate::network::join_server(server).await;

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

    #[tokio::test]
    async fn an_event_that_never_ends_fails_before_it_grows_without_bound() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut chunk = [0; 4096];
            let _ = socket.read(&mut chunk).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: ")
                .await
                .unwrap();
            let _ = socket.write_all(&vec![b'a'; MAX_EVENT_BYTES + 1]).await;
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
        .expect("the stream ends");
        server.abort();

        let error = events.last().unwrap().as_ref().unwrap_err();
        assert_eq!(error.kind(), FailureKind::MalformedResponse);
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
