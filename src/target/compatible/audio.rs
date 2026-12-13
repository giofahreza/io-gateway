use super::accounts::{self, CompatibleAccount, Service};
use axum::{
    body::Body,
    extract::ws::{
        CloseFrame as AxumCloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    str,
    time::Duration,
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const ASR_PATH: &str = "audio/transcriptions";
const TTS_PATH: &str = "audio/speech";

#[derive(Clone, Copy)]
struct TimestampGranularities {
    segments: bool,
    words: bool,
}

impl Default for TimestampGranularities {
    fn default() -> Self {
        Self {
            segments: true,
            words: false,
        }
    }
}

pub async fn dispatch(
    state: crate::AppState,
    headers: HeaderMap,
    path: &str,
    body: Bytes,
) -> Response {
    dispatch_with_audio_url_downloader(state, headers, path, body, download_public_audio_url).await
}

pub(crate) async fn dispatch_with_audio_url_downloader<F, Fut>(
    state: crate::AppState,
    headers: HeaderMap,
    path: &str,
    body: Bytes,
    download_audio_url: F,
) -> Response
where
    F: Fn(reqwest::Url) -> Fut + Send + Sync,
    Fut: Future<Output = Result<reqwest::Response, &'static str>> + Send,
{
    if !crate::check_api_key(&state, &headers) {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::UNAUTHORIZED, "Invalid gateway API key");
    }
    match path {
        ASR_PATH => transcriptions(state, headers, body).await,
        TTS_PATH => speech(state, headers, body, download_audio_url).await,
        _ => {
            crate::release_api_key_budget_before_dispatch(&state);
            error(
                &state,
                StatusCode::BAD_REQUEST,
                "Compatible audio supports transcription and speech requests for configured Qwen accounts",
            )
        }
    }
}

pub async fn realtime(
    state: crate::AppState,
    method: axum::http::Method,
    headers: HeaderMap,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> Response {
    const PATH: &str = "realtime";
    if method != axum::http::Method::GET {
        return error(
            &state,
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed for v1 realtime endpoint",
        );
    }
    let Some(authenticated) = crate::authenticate_api_key(&state, &headers) else {
        return error(&state, StatusCode::UNAUTHORIZED, "Invalid gateway API key");
    };
    let mut state = state;
    state.request_api_key_id = authenticated.id.clone();
    state.request_source_api = crate::SourceApi::V1;
    state.request_api_key_quota = crate::api_key_quota_runtime::request_context(&state);
    let routed =
        match crate::source::route_request("/v1/realtime", &uri, &method, &headers, Bytes::new()) {
            Ok(routed) => routed,
            Err(route_error) => {
                return error(&state, route_error.status, route_error.message);
            }
        };
    if routed.target != crate::source::TargetModel::Compatible {
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "Qwen realtime is available only through a Qwen Token Plan or Model Studio Compatible account",
        );
    }
    if !authenticated.access.allows_provider("compatible") {
        crate::queue_api_key_local_policy_denial(
            &state,
            "/v1/realtime",
            Some("compatible"),
            None,
            crate::api_key_policy_store::ApiKeyPolicyDecision::ScopeDenied,
            StatusCode::FORBIDDEN,
            None,
            None,
        );
        return error(
            &state,
            StatusCode::FORBIDDEN,
            "API key does not have access to compatible",
        );
    }
    let model_value = routed.upstream_query.as_deref().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == "model")
            .map(|(_, value)| value.into_owned())
    });
    let Some(model_value) = model_value else {
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "realtime model is required in the query string",
        );
    };
    let model = match selected_model(&model_value, PATH) {
        Ok(model) => model,
        Err(response) => return response,
    };
    if crate::api_key_has_input_policy(&authenticated.access) {
        crate::queue_api_key_local_policy_denial(
            &state,
            "/v1/realtime",
            Some("compatible"),
            Some(&model),
            crate::api_key_policy_store::ApiKeyPolicyDecision::MeasurementRequired,
            StatusCode::BAD_REQUEST,
            None,
            Some(crate::api_key_policy_store::ApiKeyInputMeasurement::Unknown),
        );
        return crate::api_key_measurement_required_response(crate::SourceApi::V1);
    }
    let prompt = crate::PromptMetrics::default();
    state.request_api_key_audit =
        crate::unbudgeted_api_key_request_audit(&authenticated, "/v1/realtime", &prompt);
    if let Err(response) = crate::preflight_api_key_target_dispatch(
        &state,
        &authenticated.access,
        crate::source::TargetModel::Compatible,
        0,
        crate::SourceApi::V1,
        "/v1/realtime",
        Some(&model_value),
    ) {
        return response;
    }
    let state = crate::scoped_state_for_api_key_request(
        state,
        &authenticated.access,
        Some(crate::source::TargetModel::Compatible),
        Some(0),
    );
    let accounts = qwen_accounts(&state, &model, PATH);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::SERVICE_UNAVAILABLE,
            "No enabled Qwen media account offers this realtime model",
        );
    }
    let mut last_error = None;
    for (index, account) in accounts.iter().enumerate() {
        let mut account_reservation = AccountReservationGuard::new(&state, account, index == 0);
        let upstream_url = match qwen_realtime_url(account, &model) {
            Ok(url) => url,
            Err(message) => {
                return error(&state, StatusCode::BAD_REQUEST, message);
            }
        };
        let context =
            crate::compatible_usage_context(account, Some(model.clone()), PATH, prompt.clone());
        let quota_payload =
            serde_json::to_vec(&json!({"model":model,"input_audio_buffer":{}})).unwrap_or_default();
        if let Err(response) = crate::api_key_quota_runtime::reserve_api_key_budgets_for_prepared_dispatch_with_protocol(
            &state,
            context.provider_name,
            &context.key,
            &quota_payload,
            crate::quota_usage::PreparedProtocol::Realtime,
        )
        .await
        {
            return response;
        }
        crate::record_request_started(&state, &context);
        account_reservation.dispatch_started();
        let mut usage_guard = UsageGuard::new(state.clone(), context.clone());
        let mut request = match upstream_url.as_str().into_client_request() {
            Ok(request) => request,
            Err(_) => {
                usage_guard.fail("Qwen realtime URL is invalid");
                last_error = Some("Qwen realtime URL is invalid");
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        let authorization = match HeaderValue::from_str(&format!("Bearer {}", account.api_key)) {
            Ok(value) => value,
            Err(_) => {
                usage_guard.fail("Qwen credential is invalid");
                last_error = Some("Qwen credential is invalid");
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, authorization);
        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tokio_tungstenite::connect_async(request),
        )
        .await;
        let upstream = match connected {
            Ok(Ok((upstream, _response))) => upstream,
            _ => {
                let message = "Qwen realtime handshake failed";
                usage_guard.fail(message);
                last_error = Some(message);
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        return ws.on_upgrade(move |client| async move {
            websocket_bridge(client, upstream, usage_guard).await;
        });
    }
    error(
        &state,
        StatusCode::BAD_GATEWAY,
        last_error.unwrap_or("Qwen realtime handshake failed"),
    )
}

fn qwen_realtime_url(account: &CompatibleAccount, model: &str) -> Result<url::Url, &'static str> {
    let base = account
        .qwen_media_origin()
        .ok_or("Qwen media account URL is invalid")?;
    let mut url = url::Url::parse(&base).map_err(|_| "Qwen media account URL is invalid")?;
    url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| "Qwen workspace URL is invalid")?;
    url.set_path("/api-ws/v1/realtime");
    // Qwen documents `model` as the handshake query. Session options travel
    // in realtime events; forwarding arbitrary client query parameters could
    // leak credentials or other URL data to the provider.
    url.query_pairs_mut().clear().append_pair("model", model);
    Ok(url)
}

async fn websocket_bridge(
    client: WebSocket,
    upstream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut guard: UsageGuard,
) {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message as UpstreamMessage;

    let (mut client_sink, mut client_stream) = client.split();
    let (mut upstream_sink, mut upstream_stream) = upstream.split();
    let mut usage = None;
    loop {
        tokio::select! {
            client_message = client_stream.next() => {
                match client_message {
                    Some(Ok(message)) => {
                        let close = matches!(message, AxumMessage::Close(_));
                        if let Err(_) = upstream_sink.send(to_upstream_message(message)).await {
                            guard.fail("Qwen realtime upstream write failed");
                            break;
                        }
                        if close { break; }
                    }
                    Some(Err(_)) | None => {
                        if let Some(metrics) = usage.take() { guard.succeed(metrics); }
                        else { guard.complete_unknown(); }
                        let _ = upstream_sink.close().await;
                        break;
                    }
                }
            }
            upstream_message = upstream_stream.next() => {
                match upstream_message {
                    Some(Ok(mut message)) => {
                        let mut provider_error = false;
                        if let UpstreamMessage::Text(text) = &message {
                            if let Ok(value) = serde_json::from_str::<Value>(text.as_ref()) {
                                if let Some(sanitized) = sanitized_realtime_error_frame(&value) {
                                    guard.fail("Qwen Model Studio realtime request failed");
                                    provider_error = true;
                                    message = UpstreamMessage::Text(sanitized.into());
                                } else if let Some(current) = value.pointer("/response/usage").or_else(|| value.get("usage")) {
                                    usage = Some(usage_metrics(Some(current)));
                                }
                            }
                        }
                        let close = matches!(message, UpstreamMessage::Close(_));
                        if let Some(message) = to_axum_message(message) {
                            if client_sink.send(message).await.is_err() {
                                if let Some(metrics) = usage.take() { guard.succeed(metrics); }
                                else { guard.complete_unknown(); }
                                break;
                            }
                        }
                        if provider_error {
                            let _ = upstream_sink.close().await;
                            break;
                        }
                        if close { break; }
                    }
                    Some(Err(_)) => {
                        guard.fail("Qwen realtime upstream closed with an error");
                        let _ = client_sink.send(AxumMessage::Close(Some(AxumCloseFrame {
                            code: 1011,
                            reason: "upstream websocket error".into(),
                        }))).await;
                        break;
                    }
                    None => break,
                }
            }
        }
    }
    if !guard.settled {
        if let Some(usage) = usage {
            guard.succeed(usage);
        } else {
            guard.complete_unknown();
        }
    }
}

fn sanitized_realtime_error_frame(value: &Value) -> Option<String> {
    let event_type = value.get("type").and_then(Value::as_str);
    let response_error = value
        .pointer("/response/error")
        .is_some_and(|error| !error.is_null());
    let failed_response = value
        .pointer("/response/status")
        .and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("failed"));
    let has_error = value.get("error").is_some_and(|error| !error.is_null());
    let is_error = event_type.is_some_and(|event| {
        event.eq_ignore_ascii_case("error") || event.eq_ignore_ascii_case("response.failed")
    }) || response_error
        || failed_response
        || has_error;
    if !is_error {
        return None;
    }
    let event_type = if event_type
        .is_some_and(|event| event.eq_ignore_ascii_case("response.failed"))
        || response_error
        || failed_response
    {
        "response.failed"
    } else {
        "error"
    };
    Some(
        json!({
            "type":event_type,
            "error":{"message":"Qwen Model Studio realtime request failed"}
        })
        .to_string(),
    )
}

fn to_upstream_message(message: AxumMessage) -> tokio_tungstenite::tungstenite::Message {
    use tokio_tungstenite::tungstenite::{protocol::CloseFrame, Message};
    match message {
        AxumMessage::Text(text) => Message::Text(text.into()),
        AxumMessage::Binary(bytes) => Message::Binary(bytes.into()),
        AxumMessage::Ping(bytes) => Message::Ping(bytes.into()),
        AxumMessage::Pong(bytes) => Message::Pong(bytes.into()),
        AxumMessage::Close(frame) => Message::Close(frame.map(|frame| CloseFrame {
            code: frame.code.into(),
            reason: frame.reason.to_string().into(),
        })),
    }
}

fn to_axum_message(message: tokio_tungstenite::tungstenite::Message) -> Option<AxumMessage> {
    use tokio_tungstenite::tungstenite::Message;
    match message {
        Message::Text(text) => Some(AxumMessage::Text(text.to_string())),
        Message::Binary(bytes) => Some(AxumMessage::Binary(bytes.to_vec())),
        Message::Ping(bytes) => Some(AxumMessage::Ping(bytes.to_vec())),
        Message::Pong(bytes) => Some(AxumMessage::Pong(bytes.to_vec())),
        Message::Close(frame) => Some(AxumMessage::Close(frame.map(|frame| AxumCloseFrame {
            code: frame.code.into(),
            // Close reasons are provider-controlled text just like error
            // payloads. Do not expose a credential, signed URL, or other
            // provider detail to the gateway client.
            reason: "Qwen Model Studio realtime session closed".into(),
        }))),
        Message::Frame(_) => None,
    }
}

fn error(state: &crate::AppState, status: StatusCode, message: impl Into<String>) -> Response {
    crate::source_error_response(
        state.request_source_api,
        status,
        message.into(),
        "invalid_request_error",
        None,
        "invalid_request_error",
    )
}

fn selected_model(model: &str, endpoint: &str) -> Result<String, Response> {
    let Some((target, upstream_model)) =
        crate::source::v1::provider::explicit_provider_model(model)
    else {
        return Err(unsupported(
            "Qwen Audio requests require an explicit cmp: model prefix",
        ));
    };
    if target != crate::source::TargetModel::Compatible {
        return Err(unsupported(
            "Qwen Audio is available only through a Qwen Token Plan or Model Studio Compatible account",
        ));
    }
    if !accounts::supports_qwen_audio_endpoint(&upstream_model, endpoint) {
        return Err(unsupported_for_endpoint(endpoint));
    }
    Ok(upstream_model)
}

fn unsupported(message: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, Json(JsonError::new(message))).into_response()
}

fn unsupported_for_endpoint(endpoint: &str) -> Response {
    let message = match endpoint {
        ASR_PATH => "the selected model is not a Qwen ASR model",
        TTS_PATH => "the selected model is not a Qwen TTS model",
        "realtime" => "the selected model is not a Qwen realtime model",
        _ => "the selected model does not support this Qwen Audio endpoint",
    };
    unsupported(message)
}

#[derive(serde::Serialize)]
struct JsonError<'a> {
    error: ErrorDetail<'a>,
}

#[derive(serde::Serialize)]
struct ErrorDetail<'a> {
    message: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    param: Option<&'static str>,
    code: Option<&'static str>,
}

impl<'a> JsonError<'a> {
    fn new(message: &'a str) -> Self {
        Self {
            error: ErrorDetail {
                message,
                kind: "invalid_request_error",
                param: None,
                code: None,
            },
        }
    }
}

fn qwen_endpoint(account: &CompatibleAccount, resource: &str) -> Result<String, &'static str> {
    let base = account
        .qwen_media_origin()
        .ok_or("Qwen media account URL is invalid")?;
    Ok(format!("{base}/api/v1/services/{resource}"))
}

fn prompt_metrics(value: &Value) -> crate::PromptMetrics {
    crate::prompt_metrics_from_request_value(value)
}

fn optional_string_field<'a>(value: &'a Value, field: &str) -> Result<Option<&'a str>, ()> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(()),
    }
}

fn usage_metrics(usage: Option<&Value>) -> crate::UsageMetrics {
    let mut metrics = crate::UsageMetrics::default();
    let Some(usage) = usage else {
        return metrics;
    };
    metrics.input_tokens = usage["input_tokens"].as_u64().unwrap_or_default();
    metrics.output_tokens = usage["output_tokens"].as_u64().unwrap_or_default();
    metrics.total_tokens = usage["total_tokens"]
        .as_u64()
        .unwrap_or(metrics.input_tokens.saturating_add(metrics.output_tokens));
    metrics.raw_usage = Some(usage.clone());
    metrics
}

fn safe_upstream_message(status: StatusCode) -> String {
    format!("Qwen audio request failed with HTTP {status}")
}

fn qwen_accounts(state: &crate::AppState, model: &str, endpoint: &str) -> Vec<CompatibleAccount> {
    accounts::candidate_qwen_media_accounts(state, model)
        .into_iter()
        .filter(|account| accounts::supports_audio_endpoint(account.service, model, endpoint))
        .collect()
}

async fn transcriptions(state: crate::AppState, headers: HeaderMap, body: Bytes) -> Response {
    let form = match crate::source::v1::audio::parse_multipart(&headers, &body) {
        Ok(form) => form,
        Err(message) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, message);
        }
    };
    let Some(model_field) = form.text("model") else {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "audio transcription model is required in multipart form data",
        );
    };
    let model = match selected_model(model_field.trim(), ASR_PATH) {
        Ok(model) => model,
        Err(response) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return response;
        }
    };
    let Some(file) = form.first("file") else {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::BAD_REQUEST, "audio file is required");
    };
    if file.data.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::BAD_REQUEST, "audio file is empty");
    }
    let Some((audio_format, media_type)) =
        audio_format(file.content_type.as_deref(), file.filename.as_deref())
    else {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "Qwen ASR accepts AAC, AMR, AVI, FLAC, FLV, M4A, MKV, MOV, MP3, MP4, MPEG, OGG, OPUS, WAV, WEBM, WMA, and WMV files",
        );
    };
    let fields = crate::source::v1::audio::multipart_text_fields(&form);
    let response_format = fields
        .get("response_format")
        .map(String::as_str)
        .unwrap_or("json");
    if !matches!(
        response_format,
        "json" | "text" | "verbose_json" | "srt" | "vtt"
    ) {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "Qwen transcription supports json, text, verbose_json, srt, and vtt response formats",
        );
    }
    let timestamp_granularities = match parse_timestamp_granularities(&form, response_format) {
        Ok(granularities) => granularities,
        Err(message) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, message);
        }
    };
    let stream = fields
        .get("stream")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    if stream && response_format != "json" {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "streaming transcription currently supports response_format=json",
        );
    }

    let audio_uri = format!(
        "data:{media_type};base64,{}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &file.data)
    );
    let mut content = vec![];
    if let Some(prompt) = fields
        .get("prompt")
        .filter(|value| !value.trim().is_empty())
    {
        content.push(json!({"type":"input_text","text":prompt}));
    }
    content.push(json!({"type":"input_audio","input_audio":{"data":audio_uri}}));
    let mut parameters = json!({"format":audio_format});
    if let Some(rate) = wav_sample_rate(&file.data) {
        parameters["sample_rate"] = json!(rate.to_string());
    }
    if let Some(language) = fields
        .get("language")
        .filter(|value| !value.trim().is_empty())
    {
        parameters["language_hints"] = json!([language]);
    }
    if let Some(temperature) = fields.get("temperature") {
        if !temperature
            .parse::<f32>()
            .is_ok_and(|value| value.is_finite() && value == 0.0)
        {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(
                &state,
                StatusCode::BAD_REQUEST,
                "Qwen ASR does not support nonzero temperature",
            );
        }
    }
    let payload = json!({
        "model":model,
        "input":{"messages":[{"role":"user","content":content}]},
        "parameters":parameters
    });
    let accounts = qwen_accounts(&state, &model, ASR_PATH);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::SERVICE_UNAVAILABLE,
            "No enabled Qwen Compatible account offers this ASR model",
        );
    }
    let request_prompt = prompt_metrics(&json!({"model":model,"input":fields.get("prompt")}));
    let language_hint = fields.get("language").map(String::as_str);
    let mut last_error = None;
    for (index, account) in accounts.iter().enumerate() {
        let mut account_reservation = AccountReservationGuard::new(&state, account, index == 0);
        let url = match qwen_endpoint(account, "aigc/multimodal-generation/generation") {
            Ok(url) => url,
            Err(message) => {
                crate::release_api_key_budget_before_dispatch(&state);
                return error(&state, StatusCode::BAD_REQUEST, message);
            }
        };
        let context = crate::compatible_usage_context(
            account,
            Some(model.clone()),
            ASR_PATH,
            request_prompt.clone(),
        );
        if let Err(response) =
            crate::api_key_quota_runtime::reserve_api_key_budgets_for_prepared_dispatch(
                &state,
                context.provider_name,
                &context.key,
                &serde_json::to_vec(&payload).unwrap_or_default(),
            )
            .await
        {
            return response;
        }
        crate::record_request_started(&state, &context);
        account_reservation.dispatch_started();
        let mut usage_guard = UsageGuard::new(state.clone(), context.clone());
        let request = state
            .client
            .post(url)
            .bearer_auth(&account.api_key)
            .header(header::CONTENT_TYPE, "application/json")
            // Qwen accepts SSE requests for this API. Qwen 3.0
            // may still return a single JSON result for short audio, which is
            // converted to gateway SSE below when the client requested it.
            .header("X-DashScope-SSE", if stream { "enable" } else { "disable" })
            .json(&payload);
        let upstream = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                let message = "Qwen audio connection failed";
                usage_guard.fail(message);
                last_error = Some((StatusCode::BAD_GATEWAY, message.to_string()));
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        let status = upstream.status();
        if !status.is_success() {
            let message = safe_upstream_message(status);
            usage_guard.fail(&message);
            if index + 1 < accounts.len() && crate::should_retry_account_error(status, &message) {
                last_error = Some((status, message));
                continue;
            }
            return error(&state, status, message);
        }
        let is_sse = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if stream && is_sse {
            return transcript_sse_response(upstream, usage_guard, language_hint);
        }
        let result = if is_sse {
            match collect_transcription_sse(upstream).await {
                Ok(value) => value,
                Err(()) => {
                    let message = "Qwen returned an invalid transcription stream";
                    usage_guard.fail(message);
                    return error(&state, StatusCode::BAD_GATEWAY, message);
                }
            }
        } else {
            match upstream.json::<Value>().await {
                Ok(value) => value,
                Err(_) => {
                    let message = "Qwen returned invalid transcription JSON";
                    usage_guard.fail(message);
                    return error(&state, StatusCode::BAD_GATEWAY, message);
                }
            }
        };
        if provider_error_envelope(&result) {
            let message = "Qwen transcription returned an error";
            usage_guard.fail(message);
            return error(&state, StatusCode::BAD_GATEWAY, message);
        }
        let usage = usage_metrics(result.get("usage"));
        let text = transcript_text(&result);
        if stream {
            return transcription_json_sse_response(result, text, usage_guard, language_hint);
        }
        usage_guard.succeed(usage);
        return transcription_json_response_with_granularities(
            &result,
            &text,
            result.get("usage"),
            response_format,
            language_hint,
            timestamp_granularities,
        );
    }
    let (status, message) = last_error.unwrap_or((
        StatusCode::BAD_GATEWAY,
        "Qwen audio request failed".to_string(),
    ));
    error(&state, status, message)
}

fn audio_format(
    content_type: Option<&str>,
    filename: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    let mime = content_type
        .and_then(|value| value.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let extension = filename
        .and_then(|name| name.rsplit('.').next())
        .unwrap_or("")
        .to_ascii_lowercase();
    let from_extension = match extension.as_str() {
        "aac" => Some("aac"),
        "amr" => Some("amr"),
        "avi" => Some("avi"),
        "flac" => Some("flac"),
        "flv" => Some("flv"),
        "m4a" => Some("m4a"),
        "mkv" => Some("mkv"),
        "mov" => Some("mov"),
        "mp3" => Some("mp3"),
        "mp4" => Some("mp4"),
        "mpeg" => Some("mpeg"),
        "ogg" => Some("ogg"),
        "opus" => Some("opus"),
        "wav" => Some("wav"),
        "webm" => Some("webm"),
        "wma" => Some("wma"),
        "wmv" => Some("wmv"),
        _ => None,
    };
    let from_mime = match mime.as_str() {
        "audio/aac" | "audio/x-aac" => Some("aac"),
        "audio/amr" => Some("amr"),
        "video/avi" | "video/x-msvideo" => Some("avi"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "video/x-flv" => Some("flv"),
        "audio/x-m4a" | "audio/mp4" => Some("m4a"),
        "video/x-matroska" => Some("mkv"),
        "video/quicktime" => Some("mov"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "video/mp4" => Some("mp4"),
        "video/mpeg" => Some("mpeg"),
        "audio/ogg" | "application/ogg" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/webm" | "video/webm" => Some("webm"),
        "audio/wma" | "audio/x-ms-wma" => Some("wma"),
        "video/x-ms-wmv" => Some("wmv"),
        _ => None,
    };
    let format = match (from_extension, from_mime) {
        (Some(extension), Some(mime_format)) if extension != mime_format => {
            // These container MIME types are shared by multiple formats;
            // the filename is the more precise signal when it is present.
            let shared_mime = matches!(
                (extension, mime.as_str()),
                ("mp4", "audio/mp4")
                    | ("mpeg", "audio/mpeg")
                    | ("opus", "audio/ogg")
                    | ("opus", "application/ogg")
                    | ("webm", "audio/webm")
            );
            shared_mime.then_some(extension)?
        }
        (Some(extension), _) => extension,
        (None, Some(mime_format)) => mime_format,
        (None, None) => return None,
    };
    let media_type = match format {
        "aac" => "audio/aac",
        "amr" => "audio/amr",
        "avi" => "video/x-msvideo",
        "flac" => "audio/flac",
        "flv" => "video/x-flv",
        "m4a" => "audio/mp4",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "mpeg" => "video/mpeg",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "webm" => "video/webm",
        "wma" => "audio/x-ms-wma",
        "wmv" => "video/x-ms-wmv",
        _ => return None,
    };
    Some((format, media_type))
}

fn wav_sample_rate(data: &[u8]) -> Option<u32> {
    if data.len() < 28 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return None;
    }
    let riff_size = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    let riff_end = 8_usize.checked_add(riff_size)?.min(data.len());
    let mut offset = 12_usize;
    while offset.checked_add(8)? <= riff_end {
        let chunk_size = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
        let chunk_start = offset.checked_add(8)?;
        let chunk_end = chunk_start.checked_add(chunk_size)?;
        if chunk_end > riff_end {
            return None;
        }
        if &data[offset..offset + 4] == b"fmt " {
            if chunk_size < 8 {
                return None;
            }
            let rate = u32::from_le_bytes(data[chunk_start + 4..chunk_start + 8].try_into().ok()?);
            return (rate > 0).then_some(rate);
        }
        offset = chunk_end.checked_add(chunk_size % 2)?;
    }
    None
}

fn transcript_text(value: &Value) -> String {
    let sentences = transcription_sentences(value);
    if sentences.iter().any(sentence_has_separate_punctuation) {
        return sentences
            .iter()
            .map(sentence_transcript_text)
            .collect::<String>();
    }
    value
        .pointer("/output/text")
        .or_else(|| value.pointer("/output/sentence/text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn sentence_punctuation(sentence: &Value) -> Option<&str> {
    sentence
        .get("punctuation")
        .or_else(|| sentence.get("punct"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            sentence
                .get("words")
                .and_then(Value::as_array)
                .and_then(|words| words.last())
                .and_then(|word| {
                    word.get("punctuation")
                        .or_else(|| word.get("punct"))
                        .and_then(Value::as_str)
                })
                .filter(|value| !value.is_empty())
        })
}

fn sentence_has_separate_punctuation(sentence: &Value) -> bool {
    sentence_punctuation(sentence).is_some()
}

fn sentence_transcript_text(sentence: &Value) -> String {
    let text = sentence
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let punctuation = sentence_punctuation(sentence).unwrap_or_default();
    if punctuation.is_empty() || text.ends_with(punctuation) {
        text.to_string()
    } else {
        format!("{text}{punctuation}")
    }
}

fn timestamp_granularity_field(name: &str) -> bool {
    matches!(
        name,
        "timestamp_granularities" | "timestamp_granularities[]"
    )
}

fn parse_timestamp_granularities(
    form: &crate::source::v1::audio::MultipartForm,
    response_format: &str,
) -> Result<TimestampGranularities, &'static str> {
    let mut fields = form
        .parts
        .iter()
        .filter(|part| timestamp_granularity_field(&part.name));
    let Some(first) = fields.next() else {
        return Ok(TimestampGranularities::default());
    };
    if response_format != "verbose_json" {
        return Err("timestamp_granularities requires response_format=verbose_json");
    }

    let mut granularities = TimestampGranularities {
        segments: false,
        words: false,
    };
    for field in std::iter::once(first).chain(fields) {
        if field.filename.is_some() {
            return Err("timestamp_granularities must be a text field");
        }
        let value = str::from_utf8(&field.data)
            .map_err(|_| "timestamp_granularities contains an invalid value")?
            .trim();
        match value {
            "segment" => granularities.segments = true,
            "word" => granularities.words = true,
            _ => return Err("timestamp_granularities values must be segment or word"),
        }
    }
    Ok(granularities)
}

fn word_text_with_punctuation(word: &Value, fallback_punctuation: Option<&str>) -> Option<String> {
    let text = word
        .get("text")
        .or_else(|| word.get("word"))
        .and_then(Value::as_str)?;
    if text.is_empty() {
        return None;
    }
    let punctuation = word
        .get("punctuation")
        .or_else(|| word.get("punct"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or(fallback_punctuation)
        .unwrap_or_default();
    Some(if punctuation.is_empty() || text.ends_with(punctuation) {
        text.to_string()
    } else {
        format!("{text}{punctuation}")
    })
}

fn transcription_words(value: &Value) -> Vec<Value> {
    let sentences = transcription_sentences(value);
    let mut output = Vec::new();
    for sentence in &sentences {
        let Some(words) = sentence.get("words").and_then(Value::as_array) else {
            continue;
        };
        let sentence_punctuation = sentence_punctuation(sentence);
        for (index, word) in words.iter().enumerate() {
            let (Some(start), Some(end)) = (
                sentence_time_ms(word, "begin_time"),
                sentence_time_ms(word, "end_time"),
            ) else {
                continue;
            };
            if end < start {
                continue;
            }
            let fallback_punctuation = (index + 1 == words.len())
                .then_some(sentence_punctuation)
                .flatten();
            let Some(text) = word_text_with_punctuation(word, fallback_punctuation) else {
                continue;
            };
            output.push(json!({
                "word":text,
                "start":start as f64 / 1000.0,
                "end":end as f64 / 1000.0
            }));
        }
    }
    output
}

fn transcription_sentences(value: &Value) -> Vec<Value> {
    value
        .pointer("/output/sentences")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| {
            value
                .pointer("/output/sentence")
                .cloned()
                .map(|one| vec![one])
        })
        .unwrap_or_default()
}

fn sentence_time_ms(sentence: &Value, key: &str) -> Option<u64> {
    let value = sentence.get(key)?;
    let millis = value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|value| u64::try_from(value).ok()))
        .or_else(|| {
            value
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(|value| value.round() as u64)
        })
        .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))?;
    Some(millis)
}

fn format_timestamp_ms(millis: u64, decimal: char) -> String {
    let hours = millis / 3_600_000;
    let minutes = (millis / 60_000) % 60;
    let seconds = (millis / 1_000) % 60;
    let remainder = millis % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}{decimal}{remainder:03}")
}

fn transcription_language(value: &Value, language_hint: Option<&str>) -> String {
    value
        .pointer("/output/language")
        .or_else(|| value.pointer("/output/detected_language"))
        .or_else(|| value.pointer("/output/languages/0/code"))
        .or_else(|| value.pointer("/output/sentence/language"))
        .or_else(|| value.get("language"))
        .and_then(Value::as_str)
        .filter(|language| !language.trim().is_empty())
        .or_else(|| language_hint.filter(|language| !language.trim().is_empty()))
        .unwrap_or("unknown")
        .to_string()
}

fn subtitle_text(value: &Value, format: &str) -> String {
    let separator = if format == "srt" { ',' } else { '.' };
    let mut output = String::new();
    if format == "vtt" {
        output.push_str("WEBVTT\n\n");
    }
    let mut index = 0;
    for sentence in transcription_sentences(value) {
        let (Some(start), Some(end)) = (
            sentence_time_ms(&sentence, "begin_time"),
            sentence_time_ms(&sentence, "end_time"),
        ) else {
            continue;
        };
        let text = sentence_transcript_text(&sentence);
        if end < start || text.is_empty() {
            continue;
        }
        index += 1;
        if format == "srt" {
            output.push_str(&format!("{index}\n"));
        }
        output.push_str(&format!(
            "{} --> {}\n{}\n\n",
            format_timestamp_ms(start, separator),
            format_timestamp_ms(end, separator),
            text
        ));
    }
    output
}

#[cfg(test)]
fn transcription_json_response(
    value: &Value,
    text: &str,
    usage: Option<&Value>,
    format: &str,
    language_hint: Option<&str>,
) -> Response {
    transcription_json_response_with_granularities(
        value,
        text,
        usage,
        format,
        language_hint,
        TimestampGranularities::default(),
    )
}

fn transcription_json_response_with_granularities(
    value: &Value,
    text: &str,
    usage: Option<&Value>,
    format: &str,
    language_hint: Option<&str>,
    granularities: TimestampGranularities,
) -> Response {
    match format {
        "text" | "srt" | "vtt" => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                if format == "vtt" {
                    "text/vtt; charset=utf-8"
                } else {
                    "text/plain; charset=utf-8"
                },
            )],
            if format == "text" {
                text.to_string()
            } else {
                subtitle_text(value, format)
            },
        )
            .into_response(),
        "verbose_json" => {
            let sentences = transcription_sentences(value);
            let segments: Vec<_> = if granularities.segments {
                sentences
                    .iter()
                    .enumerate()
                    .filter_map(|(index, sentence)| {
                        let start = sentence_time_ms(sentence, "begin_time")?;
                        let end = sentence_time_ms(sentence, "end_time")?;
                        if end < start {
                            return None;
                        }
                        Some(json!({
                            "id":sentence["sentence_id"].as_u64().unwrap_or(index as u64),
                            "start":start as f64 / 1000.0,
                            "end":end as f64 / 1000.0,
                            "text":sentence_transcript_text(sentence)
                        }))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let duration = usage
                .and_then(|usage| usage["duration"].as_f64())
                .filter(|duration| duration.is_finite() && *duration >= 0.0);
            let mut response = json!({
                "text":text,
                "task":"transcribe",
                "language":transcription_language(value, language_hint)
            });
            if granularities.segments {
                response["segments"] = json!(segments);
            }
            if granularities.words {
                response["words"] = json!(transcription_words(value));
            }
            if let Some(seconds) = duration {
                response["duration"] = json!(seconds);
                response["usage"] = json!({"type":"duration", "seconds":seconds});
            }
            Json(response).into_response()
        }
        _ => Json(json!({"text":text})).into_response(),
    }
}

fn sse_event(buffer: &mut BytesMut) -> Option<Bytes> {
    let crlf = buffer.windows(4).position(|window| window == b"\r\n\r\n");
    let lf = buffer.windows(2).position(|window| window == b"\n\n");
    let (end, delimiter) = match (crlf, lf) {
        (Some(crlf), Some(lf)) if crlf <= lf => (crlf, 4),
        (_, Some(lf)) => (lf, 2),
        (Some(crlf), None) => (crlf, 4),
        (None, None) => return None,
    };
    Some(buffer.split_to(end + delimiter).freeze())
}

fn sse_data(event: &[u8]) -> Option<String> {
    let value = str::from_utf8(event).ok()?;
    let data = value
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>();
    (!data.is_empty()).then(|| data.join("\n"))
}

fn sse_event_name(event: &[u8]) -> Option<&str> {
    str::from_utf8(event)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("event:"))
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn provider_error_envelope(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("error")
        || value.get("error").is_some_and(|error| {
            !error.is_null()
                && (error.is_object()
                    || error.as_array().is_some_and(|items| !items.is_empty())
                    || error.as_str().is_some_and(|message| !message.is_empty()))
        })
        || value.get("code").is_some_and(|code| match code {
            Value::String(code) => !code.is_empty() && code != "0",
            Value::Number(code) => code.as_i64().is_some_and(|code| code != 0),
            _ => false,
        })
}

fn sse_provider_error(event: &[u8], value: Option<&Value>) -> bool {
    sse_event_name(event).is_some_and(|name| name.eq_ignore_ascii_case("error"))
        || value.is_some_and(provider_error_envelope)
}

fn parse_json_sse_value(event: &[u8]) -> Result<Option<Value>, ()> {
    if sse_provider_error(event, None) {
        return Err(());
    }
    let Some(data) = sse_data(event) else {
        return Ok(None);
    };
    if data == "[DONE]" || data.trim().is_empty() {
        return Ok(None);
    }
    let value = serde_json::from_str::<Value>(&data).map_err(|_| ())?;
    if sse_provider_error(event, Some(&value)) {
        return Err(());
    }
    Ok(Some(value))
}

#[derive(Default)]
struct TranscriptionSseState {
    text: String,
    language: Option<String>,
    usage: Option<Value>,
    output: Value,
}

impl TranscriptionSseState {
    fn consume_event(
        &mut self,
        event: &[u8],
        language_hint: Option<&str>,
    ) -> Result<Option<String>, ()> {
        let Some(value) = parse_json_sse_value(event)? else {
            return Ok(None);
        };
        if let Some(output) = value.get("output") {
            self.output = output.clone();
        }
        if let Some(usage) = value.get("usage") {
            self.usage = Some(usage.clone());
        }
        if self.language.is_none() {
            let detected = transcription_language(&value, language_hint);
            if detected != "unknown" {
                self.language = Some(detected);
            }
        }
        let current = transcript_text(&value);
        let delta = if current.starts_with(&self.text) {
            current[self.text.len()..].to_string()
        } else if !current.is_empty() {
            current.clone()
        } else {
            String::new()
        };
        if !delta.is_empty() {
            self.text = if current.starts_with(&self.text) {
                current
            } else {
                format!("{}{}", self.text, delta)
            };
            Ok(Some(delta))
        } else {
            Ok(None)
        }
    }

    fn into_value(self) -> Value {
        let mut output = self.output;
        if !output.is_object() {
            output = json!({});
        }
        if !self.text.is_empty() {
            output["text"] = json!(self.text);
        }
        if let Some(language) = self.language {
            output["language"] = json!(language);
        }
        let mut result = json!({"output":output});
        if let Some(usage) = self.usage {
            result["usage"] = usage;
        }
        result
    }
}

async fn collect_transcription_sse(upstream: reqwest::Response) -> Result<Value, ()> {
    let mut stream = upstream.bytes_stream();
    let mut pending = BytesMut::new();
    let mut aggregate = TranscriptionSseState::default();
    while let Some(chunk) = stream.next().await {
        pending.extend_from_slice(&chunk.map_err(|_| ())?);
        while let Some(event) = sse_event(&mut pending) {
            aggregate.consume_event(&event, None)?;
        }
    }
    if !pending.is_empty() {
        aggregate.consume_event(&pending, None)?;
    }
    Ok(aggregate.into_value())
}

fn transcription_json_sse_response(
    value: Value,
    text: String,
    mut guard: UsageGuard,
    language_hint: Option<&str>,
) -> Response {
    let usage = usage_metrics(value.get("usage"));
    let language = transcription_language(&value, language_hint);
    let raw_usage = usage.raw_usage.clone();
    guard.succeed(usage);
    let languages = if language == "unknown" {
        vec![]
    } else {
        vec![json!({"code":language})]
    };
    let mut response = BytesMut::new();
    if !text.is_empty() {
        response.extend_from_slice(&sse_message(
            "transcript.text.delta",
            &json!({"type":"transcript.text.delta","delta":text}),
        ));
    }
    let mut done = json!({"type":"transcript.text.done","text":text,"languages":languages});
    if let Some(raw_usage) = raw_usage {
        done["usage"] = raw_usage;
    }
    response.extend_from_slice(&sse_message("transcript.text.done", &done));
    response.extend_from_slice(b"data: [DONE]\n\n");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(response.freeze()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn transcript_sse_response(
    upstream: reqwest::Response,
    guard: UsageGuard,
    language_hint: Option<&str>,
) -> Response {
    let mut stream = upstream.bytes_stream();
    let language_hint = language_hint.map(str::to_string);
    let body = async_stream::stream! {
        let mut guard = guard;
        let mut pending = BytesMut::new();
        let mut aggregate = TranscriptionSseState::default();
        let mut stream_error = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => pending.extend_from_slice(&chunk),
                Err(_) => {
                    guard.fail("Qwen transcription stream failed");
                    stream_error = true;
                    yield Err::<Bytes, io::Error>(io::Error::other("transcription stream failed"));
                    break;
                }
            }
            while let Some(event) = sse_event(&mut pending) {
                match aggregate.consume_event(&event, language_hint.as_deref()) {
                    Ok(Some(delta)) => yield Ok::<Bytes, io::Error>(sse_message("transcript.text.delta", &json!({"type":"transcript.text.delta","delta":delta}))),
                    Ok(None) => {},
                    Err(()) => {
                        guard.fail("Qwen transcription stream returned an error");
                        stream_error = true;
                        yield Ok::<Bytes, io::Error>(sse_message("error", &json!({"type":"error","error":{"message":"Qwen Model Studio transcription failed"}})));
                        break;
                    }
                }
            }
            if stream_error { break; }
        }
        if !stream_error && !pending.is_empty() {
            match aggregate.consume_event(&pending, language_hint.as_deref()) {
                Ok(Some(delta)) => yield Ok::<Bytes, io::Error>(sse_message("transcript.text.delta", &json!({"type":"transcript.text.delta","delta":delta}))),
                Ok(None) => {},
                Err(()) => {
                    guard.fail("Qwen transcription stream returned an error");
                    stream_error = true;
                    yield Ok::<Bytes, io::Error>(sse_message("error", &json!({"type":"error","error":{"message":"Qwen Model Studio transcription failed"}})));
                }
            }
        }
        if !stream_error {
            let aggregate_value = aggregate.into_value();
            guard.succeed(usage_metrics(aggregate_value.get("usage")));
            let language = transcription_language(&aggregate_value, language_hint.as_deref());
            let languages = if language == "unknown" { vec![] } else { vec![json!({"code":language})] };
            let mut done = json!({"type":"transcript.text.done","text":transcript_text(&aggregate_value),"languages":languages});
            if let Some(usage) = aggregate_value.get("usage") { done["usage"] = usage.clone(); }
            yield Ok::<Bytes, io::Error>(sse_message("transcript.text.done", &done));
            yield Ok::<Bytes, io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn sse_message(event: &str, value: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {value}\n\n"))
}

async fn speech<F, Fut>(
    state: crate::AppState,
    _headers: HeaderMap,
    body: Bytes,
    download_audio_url: F,
) -> Response
where
    F: Fn(reqwest::Url) -> Fut,
    Fut: Future<Output = Result<reqwest::Response, &'static str>>,
{
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, "Invalid JSON body");
        }
    };
    let Some(model_field) = value.get("model").and_then(Value::as_str) else {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::BAD_REQUEST, "speech model is required");
    };
    let model = match selected_model(model_field, TTS_PATH) {
        Ok(model) => model,
        Err(response) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return response;
        }
    };
    let Some(text) = value.get("input").and_then(Value::as_str) else {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "speech input text is required",
        );
    };
    if text.is_empty() || text.chars().count() > 4096 {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "speech input must contain 1 to 4096 characters",
        );
    }
    let voice = value
        .get("voice")
        .and_then(|voice| {
            voice
                .as_str()
                .or_else(|| voice.get("id").and_then(Value::as_str))
        })
        .filter(|voice| !voice.trim().is_empty());
    let Some(voice) = voice else {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::BAD_REQUEST, "speech voice is required");
    };
    let audio_format = match optional_string_field(&value, "response_format") {
        Ok(Some(format)) => format,
        Ok(None) => "mp3",
        Err(()) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(
                &state,
                StatusCode::BAD_REQUEST,
                "response_format must be a string",
            );
        }
    };
    if !matches!(audio_format, "mp3" | "opus" | "wav" | "pcm") {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "Qwen TTS supports mp3, opus, wav, and pcm response formats",
        );
    }
    let stream_format = match optional_string_field(&value, "stream_format") {
        Ok(Some(format)) => format,
        Ok(None) => "audio",
        Err(()) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(
                &state,
                StatusCode::BAD_REQUEST,
                "stream_format must be a string",
            );
        }
    };
    if !matches!(stream_format, "audio" | "sse") {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "stream_format must be audio or sse",
        );
    }
    let speed = match value.get("speed") {
        None | Some(Value::Null) => 1.0,
        Some(Value::Number(value)) => value.as_f64().unwrap_or(f64::NAN),
        Some(_) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, "speed must be a number");
        }
    };
    if !(0.5..=2.0).contains(&speed) {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "Qwen TTS speed must be between 0.5 and 2.0",
        );
    }
    let mut input = json!({
        "text":text,
        "voice":voice,
        "format":audio_format,
        "sample_rate":24000,
        "rate":speed
    });
    let instructions = match optional_string_field(&value, "instructions") {
        Ok(instructions) => instructions,
        Err(()) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(
                &state,
                StatusCode::BAD_REQUEST,
                "instructions must be a string",
            );
        }
    };
    if instructions.is_some_and(|instructions| instructions.chars().count() > 4096) {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "instructions must contain at most 4096 characters",
        );
    }
    if let Some(instructions) = instructions {
        input["instruction"] = json!(instructions);
    }
    let language = match optional_string_field(&value, "language") {
        Ok(language) => language,
        Err(()) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, "language must be a string");
        }
    };
    if let Some(language) = language {
        input["language_hints"] = json!([language]);
    }
    let payload = json!({"model":model,"input":input});
    let stream = match value.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(stream)) => *stream,
        Some(_) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, "stream must be a boolean");
        }
    };
    let stream_requested = stream || value.get("stream_format").and_then(Value::as_str).is_some();
    let accounts = qwen_accounts(&state, &model, TTS_PATH);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::SERVICE_UNAVAILABLE,
            "No enabled Qwen Compatible account offers this TTS model",
        );
    }
    let request_prompt = prompt_metrics(&value);
    let mut last_error = None;
    for (index, account) in accounts.iter().enumerate() {
        let mut account_reservation = AccountReservationGuard::new(&state, account, index == 0);
        let url = match qwen_endpoint(account, "audio/tts/SpeechSynthesizer") {
            Ok(url) => url,
            Err(message) => {
                crate::release_api_key_budget_before_dispatch(&state);
                return error(&state, StatusCode::BAD_REQUEST, message);
            }
        };
        let context = crate::compatible_usage_context(
            account,
            Some(model.clone()),
            TTS_PATH,
            request_prompt.clone(),
        );
        if let Err(response) =
            crate::api_key_quota_runtime::reserve_api_key_budgets_for_prepared_dispatch(
                &state,
                context.provider_name,
                &context.key,
                &serde_json::to_vec(&payload).unwrap_or_default(),
            )
            .await
        {
            return response;
        }
        crate::record_request_started(&state, &context);
        account_reservation.dispatch_started();
        let mut usage_guard = UsageGuard::new(state.clone(), context.clone());
        let request = state
            .client
            .post(url)
            .bearer_auth(&account.api_key)
            .header(header::CONTENT_TYPE, "application/json")
            .json(&payload);
        // Model Studio documents omitted X-DashScope-SSE as the completed
        // JSON response mode; only streaming requests set it to `enable`.
        let request = if stream_requested {
            request.header("X-DashScope-SSE", "enable")
        } else {
            request
        };
        let upstream = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                let message = "Qwen audio connection failed";
                usage_guard.fail(message);
                last_error = Some((StatusCode::BAD_GATEWAY, message.to_string()));
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        let status = upstream.status();
        if !status.is_success() {
            let message = safe_upstream_message(status);
            usage_guard.fail(&message);
            if index + 1 < accounts.len() && crate::should_retry_account_error(status, &message) {
                last_error = Some((status, message));
                continue;
            }
            return error(&state, status, message);
        }
        let content_type = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if content_type == "text/event-stream" {
            return speech_sse_response(
                upstream,
                usage_guard,
                audio_format,
                if stream_requested {
                    stream_format
                } else {
                    "audio"
                },
            );
        }
        if content_type.starts_with("audio/") || content_type == "application/octet-stream" {
            return speech_binary_response(
                upstream,
                usage_guard,
                audio_format,
                if stream_requested {
                    stream_format
                } else {
                    "audio"
                },
            );
        }
        let result = match upstream.json::<Value>().await {
            Ok(value) => value,
            Err(_) => {
                let message = "Qwen returned invalid speech JSON";
                usage_guard.fail(message);
                return error(&state, StatusCode::BAD_GATEWAY, message);
            }
        };
        if provider_error_envelope(&result) {
            let message = "Qwen speech request returned an error";
            usage_guard.fail(message);
            return error(&state, StatusCode::BAD_GATEWAY, message);
        }
        if stream_requested {
            return speech_json_response(
                result,
                usage_guard,
                audio_format,
                stream_format,
                &download_audio_url,
            )
            .await;
        }
        let usage = usage_metrics(result.get("usage"));
        if let Some(data) = result
            .pointer("/output/audio/data")
            .and_then(Value::as_str)
            .filter(|data| !data.is_empty())
        {
            let bytes =
                match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data) {
                    Ok(bytes) => Bytes::from(bytes),
                    Err(_) => {
                        let message = "Qwen returned invalid audio data";
                        usage_guard.fail(message);
                        return error(&state, StatusCode::BAD_GATEWAY, message);
                    }
                };
            usage_guard.succeed(usage);
            return audio_response(bytes, audio_format);
        }
        let Some(audio_url) = result.pointer("/output/audio/url").and_then(Value::as_str) else {
            let message = "Qwen speech response did not contain audio data or a download URL";
            usage_guard.fail(message);
            return error(&state, StatusCode::BAD_GATEWAY, message);
        };
        let audio_url = match validated_audio_url(audio_url) {
            Ok(url) => url,
            Err(message) => {
                usage_guard.fail(message);
                return error(&state, StatusCode::BAD_GATEWAY, message);
            }
        };
        let download = match download_audio_url(audio_url).await {
            Ok(response) => response,
            Err(_) => {
                let message = "Qwen audio download failed";
                usage_guard.fail(message);
                return error(&state, StatusCode::BAD_GATEWAY, message);
            }
        };
        return stream_download_response(download, usage_guard, usage, audio_format);
    }
    let (status, message) = last_error.unwrap_or((
        StatusCode::BAD_GATEWAY,
        "Qwen audio request failed".to_string(),
    ));
    error(&state, status, message)
}

async fn speech_json_response<F, Fut>(
    result: Value,
    guard: UsageGuard,
    audio_format: &str,
    stream_format: &str,
    download_audio_url: &F,
) -> Response
where
    F: Fn(reqwest::Url) -> Fut,
    Fut: Future<Output = Result<reqwest::Response, &'static str>>,
{
    let usage = usage_metrics(result.get("usage"));
    if let Some(data) = result
        .pointer("/output/audio/data")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
    {
        let bytes = match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data) {
            Ok(bytes) => Bytes::from(bytes),
            Err(_) => {
                let message = "Qwen returned invalid audio data";
                let mut guard = guard;
                guard.fail(message);
                return error(&guard.state, StatusCode::BAD_GATEWAY, message);
            }
        };
        return speech_bytes_response(bytes, guard, usage, audio_format, stream_format);
    }
    let Some(audio_url) = result.pointer("/output/audio/url").and_then(Value::as_str) else {
        let message = "Qwen speech response did not contain audio data or a download URL";
        let mut guard = guard;
        guard.fail(message);
        return error(&guard.state, StatusCode::BAD_GATEWAY, message);
    };
    let audio_url = match validated_audio_url(audio_url) {
        Ok(url) => url,
        Err(message) => {
            let mut guard = guard;
            guard.fail(message);
            return error(&guard.state, StatusCode::BAD_GATEWAY, message);
        }
    };
    let download = match download_audio_url(audio_url).await {
        Ok(response) => response,
        Err(_) => {
            let message = "Qwen audio download failed";
            let mut guard = guard;
            guard.fail(message);
            return error(&guard.state, StatusCode::BAD_GATEWAY, message);
        }
    };
    if stream_format == "sse" {
        stream_download_sse_response(download, guard, usage)
    } else {
        stream_download_response(download, guard, usage, audio_format)
    }
}

fn speech_bytes_response(
    bytes: Bytes,
    mut guard: UsageGuard,
    usage: crate::UsageMetrics,
    audio_format: &str,
    stream_format: &str,
) -> Response {
    if stream_format != "sse" {
        guard.succeed(usage);
        return audio_response(bytes, audio_format);
    }
    guard.succeed(usage);
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    let mut body = BytesMut::new();
    body.extend_from_slice(&sse_message(
        "audio.speech.started",
        &json!({"type":"audio.speech.started"}),
    ));
    body.extend_from_slice(&sse_message(
        "audio.speech.delta",
        &json!({"type":"audio.speech.delta","delta":encoded}),
    ));
    body.extend_from_slice(&sse_message(
        "audio.speech.done",
        &json!({"type":"audio.speech.done"}),
    ));
    body.extend_from_slice(b"data: [DONE]\n\n");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body.freeze()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn speech_binary_response(
    upstream: reqwest::Response,
    guard: UsageGuard,
    audio_format: &str,
    stream_format: &str,
) -> Response {
    let mut stream = upstream.bytes_stream();
    let audio_format = audio_format.to_string();
    let stream_format = stream_format.to_string();
    let content_type = if stream_format == "sse" {
        "text/event-stream; charset=utf-8"
    } else {
        audio_content_type(&audio_format)
    };
    let body = async_stream::stream! {
        let mut guard = guard;
        if stream_format == "sse" {
            yield Ok::<Bytes, io::Error>(sse_message("audio.speech.started", &json!({"type":"audio.speech.started"})));
        }
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) if stream_format == "sse" => {
                    let delta = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &chunk);
                    yield Ok::<Bytes, io::Error>(sse_message("audio.speech.delta", &json!({"type":"audio.speech.delta","delta":delta})));
                }
                Ok(chunk) => yield Ok::<Bytes, io::Error>(chunk),
                Err(_) => {
                    guard.fail("Qwen speech stream failed");
                    yield Err::<Bytes, io::Error>(io::Error::other("speech stream failed"));
                    return;
                }
            }
        }
        guard.complete_unknown();
        if stream_format == "sse" {
            yield Ok::<Bytes, io::Error>(sse_message("audio.speech.done", &json!({"type":"audio.speech.done"})));
            yield Ok::<Bytes, io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn validated_audio_url(value: &str) -> Result<reqwest::Url, &'static str> {
    let mut url = reqwest::Url::parse(value).map_err(|_| "Qwen returned an invalid audio URL")?;
    // Qwen Token Plan currently returns temporary audio links with the HTTP
    // scheme, while the same signed link is served over HTTPS. Upgrade only
    // default-port HTTP URLs so the signed query is never sent in cleartext.
    if url.scheme() == "http" {
        if url.port().is_some_and(|port| port != 80) {
            return Err("Qwen returned an unsafe audio URL");
        }
        url.set_scheme("https")
            .map_err(|_| "Qwen returned an unsafe audio URL")?;
        url.set_port(None)
            .map_err(|_| "Qwen returned an unsafe audio URL")?;
    }
    let host = url.host_str().unwrap_or_default();
    let private_ip = parse_ip_host(host).is_some_and(|address| !is_public_unicast_ip(address));
    if url.scheme() != "https"
        || host.is_empty()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port().is_some_and(|port| port != 443)
        || host.eq_ignore_ascii_case("localhost")
        || host.ends_with(".localhost")
        || private_ip
    {
        return Err("Qwen returned an unsafe audio URL");
    }
    Ok(url)
}

fn parse_ip_host(host: &str) -> Option<IpAddr> {
    host.parse::<IpAddr>().ok().or_else(|| {
        host.strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .and_then(|host| host.parse::<IpAddr>().ok())
    })
}

fn is_public_unicast_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_private()
                && !address.is_link_local()
                && !address.is_broadcast()
                && !address.is_multicast()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 192 && b == 0 && c == 2)
                && !(a == 192 && b == 88 && c == 99)
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 198 && b == 51 && c == 100)
                && !(a == 203 && b == 0 && c == 113)
        }
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public_unicast_ip(IpAddr::V4(mapped));
            }
            let segments = address.segments();
            let global_unicast = segments[0] & 0xe000 == 0x2000; // 2000::/3
            global_unicast
                && !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_multicast()
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8) // documentation
                && !(segments[0] == 0x2001 && segments[1] <= 0x01ff) // special-use / transition
                && segments[0] != 0x2002 // 6to4 may embed a private IPv4 destination
        }
    }
}

async fn download_public_audio_url(
    mut url: reqwest::Url,
) -> Result<reqwest::Response, &'static str> {
    const MAX_REDIRECTS: usize = 5;
    for redirects in 0..=MAX_REDIRECTS {
        url = validated_audio_url(url.as_str())?;
        let host = url.host_str().ok_or("Qwen returned an invalid audio URL")?;
        let port = url
            .port_or_known_default()
            .ok_or("Qwen returned an invalid audio URL")?;
        let addresses = match parse_ip_host(host) {
            Some(address) => vec![SocketAddr::new(address, port)],
            None => tokio::net::lookup_host((host, port))
                .await
                .map_err(|_| "Qwen audio download failed")?
                .collect::<Vec<_>>(),
        };
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|addr| !is_public_unicast_ip(addr.ip()))
        {
            return Err("Qwen returned an unsafe audio URL");
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            // DNS validation and address pinning must apply to the socket
            // destination. A forward proxy would resolve the hostname itself
            // and bypass the checked addresses.
            .no_proxy()
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|_| "Qwen audio download failed")?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| "Qwen audio download failed")?;
        if response.status().is_redirection() {
            if redirects == MAX_REDIRECTS {
                return Err("Qwen audio download exceeded redirect limit");
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or("Qwen audio download redirect was invalid")?;
            url = validate_audio_redirect(&url, location)?;
            continue;
        }
        if !response.status().is_success() {
            return Err("Qwen audio download failed");
        }
        return Ok(response);
    }
    Err("Qwen audio download exceeded redirect limit")
}

fn validate_audio_redirect(
    current: &reqwest::Url,
    location: &str,
) -> Result<reqwest::Url, &'static str> {
    let next = current
        .join(location)
        .map_err(|_| "Qwen audio download redirect was invalid")?;
    validated_audio_url(next.as_str())
}

fn audio_response(bytes: Bytes, format: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, audio_content_type(format))
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn has_token_usage(metrics: &crate::UsageMetrics) -> bool {
    metrics.raw_usage.as_ref().is_some_and(|usage| {
        usage.get("input_tokens").and_then(Value::as_u64).is_some()
            && usage.get("output_tokens").and_then(Value::as_u64).is_some()
    })
}

fn record_usage_or_unknown(
    state: &crate::AppState,
    context: &crate::UsageContext,
    usage: &crate::UsageMetrics,
) {
    if has_token_usage(usage) {
        crate::record_usage_success(state, context, usage);
    } else {
        crate::record_request_completed_with_unknown_usage_and_raw_usage(
            state,
            context,
            usage.raw_usage.clone(),
        );
    }
}

fn audio_content_type(format: &str) -> &'static str {
    match format {
        "mp3" => "audio/mpeg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        _ => "application/octet-stream",
    }
}

fn stream_download_response(
    download: reqwest::Response,
    guard: UsageGuard,
    usage: crate::UsageMetrics,
    format: &str,
) -> Response {
    let mut stream = download.bytes_stream();
    let format = audio_content_type(format);
    let body = async_stream::stream! {
        let mut guard = guard;
        loop {
            match stream.next().await {
                Some(Ok(chunk)) => yield Ok::<Bytes, io::Error>(chunk),
                Some(Err(_)) => {
                    guard.fail("Qwen audio download failed");
                    yield Err::<Bytes, io::Error>(io::Error::other("audio download failed"));
                    break;
                }
                None => {
                    guard.succeed(usage);
                    break;
                }
            }
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, format)
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn stream_download_sse_response(
    download: reqwest::Response,
    guard: UsageGuard,
    usage: crate::UsageMetrics,
) -> Response {
    let mut stream = download.bytes_stream();
    let body = async_stream::stream! {
        let mut guard = guard;
        yield Ok::<Bytes, io::Error>(sse_message("audio.speech.started", &json!({"type":"audio.speech.started"})));
        loop {
            match stream.next().await {
                Some(Ok(chunk)) => {
                    let delta = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &chunk);
                    yield Ok::<Bytes, io::Error>(sse_message("audio.speech.delta", &json!({"type":"audio.speech.delta","delta":delta})));
                }
                Some(Err(_)) => {
                    guard.fail("Qwen audio download failed");
                    yield Err::<Bytes, io::Error>(io::Error::other("audio download failed"));
                    break;
                }
                None => {
                    guard.succeed(usage);
                    yield Ok::<Bytes, io::Error>(sse_message("audio.speech.done", &json!({"type":"audio.speech.done"})));
                    yield Ok::<Bytes, io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
                    break;
                }
            }
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn speech_sse_response(
    upstream: reqwest::Response,
    guard: UsageGuard,
    audio_format: &str,
    stream_format: &str,
) -> Response {
    let mut stream = upstream.bytes_stream();
    let audio_format = audio_format.to_string();
    let stream_format = stream_format.to_string();
    let content_type = if stream_format == "sse" {
        "text/event-stream; charset=utf-8"
    } else {
        audio_content_type(&audio_format)
    };
    let body = async_stream::stream! {
        let mut guard = guard;
        let mut pending = BytesMut::new();
        let mut usage = None;
        let mut failed = false;
        let mut saw_audio = false;
        if stream_format == "sse" {
            yield Ok::<Bytes, io::Error>(sse_message("audio.speech.started", &json!({"type":"audio.speech.started"})));
        }
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => pending.extend_from_slice(&chunk),
                Err(_) => {
                    guard.fail("Qwen speech stream failed");
                    failed = true;
                    yield Err::<Bytes, io::Error>(io::Error::other("speech stream failed"));
                    break;
                }
            }
            while let Some(event) = sse_event(&mut pending) {
                let value = match parse_json_sse_value(&event) {
                    Ok(Some(value)) => value,
                    Ok(None) => continue,
                    Err(()) => {
                        guard.fail("Qwen speech stream returned an error");
                        failed = true;
                        yield Ok::<Bytes, io::Error>(sse_message("error", &json!({"type":"error","error":{"message":"Qwen Model Studio speech generation failed"}})));
                        break;
                    }
                };
                if let Some(current_usage) = value.get("usage") { usage = Some(current_usage.clone()); }
                let Some(audio_data) = value.pointer("/output/audio/data").and_then(Value::as_str).filter(|data| !data.is_empty()) else { continue };
                saw_audio = true;
                if stream_format == "sse" {
                    yield Ok::<Bytes, io::Error>(sse_message("audio.speech.delta", &json!({"type":"audio.speech.delta","delta":audio_data})));
                } else {
                    match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, audio_data) {
                        Ok(bytes) => yield Ok::<Bytes, io::Error>(Bytes::from(bytes)),
                        Err(_) => {
                            guard.fail("Qwen returned invalid audio data");
                            failed = true;
                            yield Err::<Bytes, io::Error>(io::Error::other("invalid audio data"));
                            break;
                        }
                    }
                }
            }
            if failed { break; }
        }
        if !failed && !pending.is_empty() {
            pending.extend_from_slice(b"\n\n");
            while let Some(event) = sse_event(&mut pending) {
                let value = match parse_json_sse_value(&event) {
                    Ok(Some(value)) => value,
                    Ok(None) => continue,
                    Err(()) => {
                        guard.fail("Qwen speech stream returned an error");
                        failed = true;
                        yield Ok::<Bytes, io::Error>(sse_message("error", &json!({"type":"error","error":{"message":"Qwen Model Studio speech generation failed"}})));
                        break;
                    }
                };
                if let Some(current_usage) = value.get("usage") { usage = Some(current_usage.clone()); }
                let Some(audio_data) = value.pointer("/output/audio/data").and_then(Value::as_str).filter(|data| !data.is_empty()) else { continue };
                saw_audio = true;
                if stream_format == "sse" {
                    yield Ok::<Bytes, io::Error>(sse_message("audio.speech.delta", &json!({"type":"audio.speech.delta","delta":audio_data})));
                } else {
                    match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, audio_data) {
                        Ok(bytes) => yield Ok::<Bytes, io::Error>(Bytes::from(bytes)),
                        Err(_) => {
                            guard.fail("Qwen returned invalid audio data");
                            failed = true;
                            yield Err::<Bytes, io::Error>(io::Error::other("invalid audio data"));
                            break;
                        }
                    }
                }
            }
        }
        if !failed && !saw_audio {
            guard.fail("Qwen speech stream returned no audio");
            failed = true;
            if stream_format == "sse" {
                yield Ok::<Bytes, io::Error>(sse_message("error", &json!({"type":"error","error":{"message":"Qwen Model Studio speech generation failed"}})));
            } else {
                yield Err::<Bytes, io::Error>(io::Error::other("speech stream returned no audio"));
            }
        }
        if !failed {
            guard.succeed(usage_metrics(usage.as_ref()));
            if stream_format == "sse" {
                yield Ok::<Bytes, io::Error>(sse_message("audio.speech.done", &json!({"type":"audio.speech.done"})));
                yield Ok::<Bytes, io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
            }
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

struct UsageGuard {
    state: crate::AppState,
    context: crate::UsageContext,
    settled: bool,
}

// Account selection reserves the first candidate before any async policy or
// provider setup work. Release that reservation if this attempt returns or is
// cancelled before record_request_started consumes it.
struct AccountReservationGuard {
    state: crate::AppState,
    account_key: Option<String>,
}

impl AccountReservationGuard {
    fn new(state: &crate::AppState, account: &CompatibleAccount, reserved: bool) -> Self {
        Self {
            state: state.clone(),
            account_key: reserved.then(|| crate::compatible_stats_key(account)),
        }
    }

    fn dispatch_started(&mut self) {
        self.account_key = None;
    }
}

impl Drop for AccountReservationGuard {
    fn drop(&mut self) {
        if let Some(key) = &self.account_key {
            crate::router_reservation_cancelled(&self.state, "compatible", key);
        }
    }
}

impl UsageGuard {
    fn new(state: crate::AppState, context: crate::UsageContext) -> Self {
        Self {
            state,
            context,
            settled: false,
        }
    }

    fn succeed(&mut self, usage: crate::UsageMetrics) {
        if !self.settled {
            record_usage_or_unknown(&self.state, &self.context, &usage);
            self.settled = true;
        }
    }

    fn complete_unknown(&mut self) {
        if !self.settled {
            crate::record_request_completed_with_unknown_usage(&self.state, &self.context);
            self.settled = true;
        }
    }

    fn fail(&mut self, message: &str) {
        if !self.settled {
            crate::record_request_error(&self.state, &self.context, message);
            self.settled = true;
        }
    }
}

impl Drop for UsageGuard {
    fn drop(&mut self) {
        if !self.settled {
            // A downstream cancellation should settle its request budget and
            // remain visible in account statistics, but it does not prove the
            // selected provider account is unhealthy.
            crate::record_request_error_with_health(
                &self.state,
                &self.context,
                "Qwen audio stream was cancelled before completion",
                false,
            );
            self.settled = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_006_websocket_frame_conversion_preserves_control_frame_payloads() {
        use tokio_tungstenite::tungstenite::Message;

        let ping = to_upstream_message(AxumMessage::Ping(vec![7, 9]));
        assert!(matches!(ping, Message::Ping(ref bytes) if bytes.as_ref() == [7, 9]));
        let pong = to_upstream_message(AxumMessage::Pong(vec![3]));
        assert!(matches!(pong, Message::Pong(ref bytes) if bytes.as_ref() == [3]));
        let close = to_upstream_message(AxumMessage::Close(None));
        assert!(matches!(close, Message::Close(None)));
        assert!(matches!(
            to_axum_message(Message::Ping(vec![4].into())),
            Some(AxumMessage::Ping(ref bytes)) if bytes.as_slice() == [4]
        ));
        assert!(matches!(
            to_axum_message(Message::Close(Some(
                tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: 4000_u16.into(),
                    reason: "provider-secret https://private.example/?sig=secret".into(),
                }
            ))),
            Some(AxumMessage::Close(Some(frame)))
                if frame.code == 4000
                    && frame.reason == "Qwen Model Studio realtime session closed"
        ));
    }

    #[test]
    fn ac_004_rejects_sse_error_envelopes_without_a_code_field() {
        let mut state = TranscriptionSseState::default();
        let event = b"event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"private provider detail\"}}\n\n";
        assert!(state.consume_event(event, None).is_err());
    }

    #[test]
    fn ac_004_malformed_transcription_sse_json_is_an_error() {
        let mut state = TranscriptionSseState::default();
        assert!(state.consume_event(b"data: {not-json}\n\n", None).is_err());
    }

    #[test]
    fn ac_005_malformed_speech_sse_json_is_an_error() {
        assert!(parse_json_sse_value(b"data: {not-json}\n\n").is_err());
    }

    #[test]
    fn ac_004_wav_parser_finds_fmt_chunk_after_odd_padded_metadata() {
        let mut wav = b"RIFF\0\0\0\0WAVE".to_vec();
        wav.extend_from_slice(b"JUNK");
        wav.extend_from_slice(&3_u32.to_le_bytes());
        wav.extend_from_slice(b"abc\0");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&24_000_u32.to_le_bytes());
        wav.extend_from_slice(&48_000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        let riff_size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&riff_size.to_le_bytes());

        assert_eq!(wav_sample_rate(&wav), Some(24_000));
    }

    #[test]
    fn ac_002_only_exact_qwen_audio_models_are_eligible_on_the_compatible_target() {
        assert_eq!(
            selected_model("cmp:qwen-audio-3.0-asr-flash", ASR_PATH).unwrap(),
            "qwen-audio-3.0-asr-flash"
        );
        for model in [
            "qwen:qwen-audio-3.0-asr-flash",
            "cod:gpt-5.4",
            "cmp:qwen-audio-3.0-asr-flash-preview",
            "cmp:qwen-audio-3.0-tts-plus",
            "qwen-audio-3.0-asr-flash",
        ] {
            assert!(selected_model(model, ASR_PATH).is_err(), "{model}");
        }
    }

    #[test]
    fn ac_003_upstream_audio_paths_use_the_selected_workspace_origin() {
        let account = CompatibleAccount {
            service: Service::QwenModelStudio,
            api_key: "selected-account-key".into(),
            base_url: Some("https://workspace-123.cn-beijing.maas.aliyuncs.com".into()),
            ..Default::default()
        };
        assert_eq!(
            qwen_endpoint(&account, "audio/tts/SpeechSynthesizer").unwrap(),
            "https://workspace-123.cn-beijing.maas.aliyuncs.com/api/v1/services/audio/tts/SpeechSynthesizer"
        );
        assert_eq!(
            qwen_endpoint(&account, "aigc/multimodal-generation/generation").unwrap(),
            "https://workspace-123.cn-beijing.maas.aliyuncs.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert_eq!(
            qwen_realtime_url(&account, "qwen-audio-3.0-realtime-plus")
                .unwrap()
                .as_str(),
            "wss://workspace-123.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime?model=qwen-audio-3.0-realtime-plus"
        );

        let generic = CompatibleAccount {
            service: Service::Custom,
            base_url: account.base_url.clone(),
            ..Default::default()
        };
        assert!(qwen_endpoint(&generic, "audio/tts/SpeechSynthesizer").is_err());
        assert!(qwen_realtime_url(&generic, "qwen-audio-3.0-realtime-plus").is_err());
    }

    #[test]
    fn ac_022_token_plan_audio_routes_use_provider_media_origin() {
        let account = CompatibleAccount {
            service: Service::QwenTokenPlan,
            api_key: "selected-token-plan-key".into(),
            base_url: Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1".into()),
            anthropic_base_url: Some(
                "https://token-plan.maas.qwencloudapi.com/apps/anthropic".into(),
            ),
            ..Default::default()
        };
        assert_eq!(
            qwen_endpoint(&account, "audio/tts/SpeechSynthesizer").unwrap(),
            "https://token-plan.maas.qwencloudapi.com/api/v1/services/audio/tts/SpeechSynthesizer"
        );
        assert_eq!(
            qwen_endpoint(&account, "aigc/multimodal-generation/generation").unwrap(),
            "https://token-plan.maas.qwencloudapi.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert_eq!(
            qwen_realtime_url(&account, "qwen-audio-3.0-realtime-plus")
                .unwrap()
                .as_str(),
            "wss://token-plan.maas.qwencloudapi.com/api-ws/v1/realtime?model=qwen-audio-3.0-realtime-plus"
        );
        assert_eq!(
            account.base_url.as_deref(),
            Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1")
        );
        assert_eq!(
            account.anthropic_base_url.as_deref(),
            Some("https://token-plan.maas.qwencloudapi.com/apps/anthropic")
        );
    }

    #[test]
    fn ac_006_realtime_forwarding_drops_unrecognized_query_parameters() {
        let account = CompatibleAccount {
            service: Service::QwenModelStudio,
            base_url: Some("https://workspace-123.cn-beijing.maas.aliyuncs.com".into()),
            ..Default::default()
        };
        let url = qwen_realtime_url(&account, "qwen-audio-3.0-realtime-plus").unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            query.get("model").map(String::as_str),
            Some("qwen-audio-3.0-realtime-plus")
        );
        assert!(!query.contains_key("temperature"));
        assert!(!query.contains_key("api_key"));
    }

    #[test]
    fn ac_011_accepts_secure_provider_returned_hosts_without_a_fixed_domain_contract() {
        assert!(validated_audio_url(
            "https://temporary-audio.storage.example.net/result.wav?signature=temporary"
        )
        .is_ok());
    }

    #[test]
    fn ac_011_audio_redirect_targets_are_revalidated() {
        let current =
            reqwest::Url::parse("https://temporary-audio.example.net/result.wav").unwrap();
        assert!(validate_audio_redirect(&current, "https://cdn.example.net/result.wav").is_ok());
        let upgraded =
            validate_audio_redirect(&current, "http://public.example.net/audio.wav").unwrap();
        assert_eq!(upgraded.as_str(), "https://public.example.net/audio.wav");
        for location in [
            "http://public.example.net:8080/audio.wav",
            "https://127.0.0.1/audio.wav",
            "https://[::1]/audio.wav",
            "https://user:pass@cdn.example.net/audio.wav",
        ] {
            assert!(
                validate_audio_redirect(&current, location).is_err(),
                "{location}"
            );
        }
    }

    #[test]
    fn ac_010_dropped_attempt_guard_records_cancellation_once() {
        let state = crate::test_app_state();
        let account = CompatibleAccount {
            account_id: "cancelled-audio-account".into(),
            label: "cancelled audio account".into(),
            ..Default::default()
        };
        let context = crate::compatible_usage_context(
            &account,
            Some("qwen-audio-3.0-tts-plus".into()),
            TTS_PATH,
            crate::PromptMetrics::default(),
        );
        crate::record_request_started(&state, &context);
        drop(UsageGuard::new(state.clone(), context));

        let stats = state.stats.lock().unwrap();
        assert_eq!(stats.total_requests, 1);
        assert_eq!(stats.total_errors, 1);
        assert_eq!(stats.compatible_accounts[0].errors, 1);
    }

    #[test]
    fn ac_010_account_reservation_guard_cancels_only_pre_dispatch_reservations() {
        let state = crate::test_app_state();
        let account = CompatibleAccount {
            account_id: "audio-reservation-account".into(),
            label: "audio reservation account".into(),
            ..Default::default()
        };
        let key = crate::compatible_stats_key(&account);
        let router_key = crate::account_router_key("compatible", &key);

        crate::router_reserve_account(&state, "compatible", &key);
        {
            let _reservation = AccountReservationGuard::new(&state, &account, true);
            let router = state.account_router.lock().unwrap();
            let runtime = router.get(&router_key).unwrap();
            assert_eq!(runtime.active_requests, 1);
            assert_eq!(runtime.reserved_requests, 1);
        }
        {
            let router = state.account_router.lock().unwrap();
            let runtime = router.get(&router_key).unwrap();
            assert_eq!(runtime.active_requests, 0);
            assert_eq!(runtime.reserved_requests, 0);
        }

        crate::router_reserve_account(&state, "compatible", &key);
        let context = crate::compatible_usage_context(
            &account,
            Some("qwen-audio-3.0-tts-plus".into()),
            TTS_PATH,
            crate::PromptMetrics::default(),
        );
        let mut reservation = AccountReservationGuard::new(&state, &account, true);
        crate::record_request_started(&state, &context);
        reservation.dispatch_started();
        drop(reservation);
        {
            let router = state.account_router.lock().unwrap();
            let runtime = router.get(&router_key).unwrap();
            assert_eq!(runtime.active_requests, 1);
            assert_eq!(runtime.reserved_requests, 0);
        }
        UsageGuard::new(state.clone(), context).fail("mock dispatch failure");
        let router = state.account_router.lock().unwrap();
        let runtime = router.get(&router_key).unwrap();
        assert_eq!(runtime.active_requests, 0);
        assert_eq!(runtime.reserved_requests, 0);
    }

    #[test]
    fn ac_004_maps_multipart_audio_to_qwen_data_uri_and_context() {
        let bytes = b"RIFF\x00\x00\x00\x00WAVEfmt ";
        let uri = format!(
            "data:audio/wav;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        );
        assert_eq!(uri, "data:audio/wav;base64,UklGRgAAAABXQVZFZm10IA==");
        assert_eq!(
            audio_format(Some("audio/x-wav; rate=16000"), None),
            Some(("wav", "audio/wav"))
        );
        assert_eq!(
            audio_format(None, Some("sample.mp3")),
            Some(("mp3", "audio/mpeg"))
        );
        assert_eq!(
            audio_format(Some("video/webm"), Some("sample.webm")),
            Some(("webm", "video/webm"))
        );
        for extension in [
            "aac", "amr", "avi", "flac", "flv", "m4a", "mkv", "mov", "mp3", "mp4", "mpeg", "ogg",
            "opus", "wav", "webm", "wma", "wmv",
        ] {
            assert!(
                audio_format(None, Some(&format!("input.{extension}"))).is_some(),
                "{extension}"
            );
        }
        assert_eq!(audio_format(Some("audio/wav"), Some("input.mp3")), None);
    }

    #[test]
    fn ac_005_maps_tts_sse_audio_chunks_to_openai_audio_bytes_or_events() {
        let event = br#"data:{"output":{"audio":{"data":"AQID"}},"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
        let value: Value = serde_json::from_str(sse_data(event).as_deref().unwrap()).unwrap();
        assert_eq!(
            value.pointer("/output/audio/data").and_then(Value::as_str),
            Some("AQID")
        );
        assert_eq!(usage_metrics(value.get("usage")).total_tokens, 5);
        assert_eq!(
            sse_message("audio.speech.delta", &json!({"delta":"AQID"})).as_ref(),
            b"event: audio.speech.delta\ndata: {\"delta\":\"AQID\"}\n\n"
        );
    }

    #[tokio::test]
    async fn ac_004_converts_qwen_sentence_timestamps_to_srt_and_vtt() {
        let value = json!({
            "output": {
                "text": "First. Second.",
                "sentences": [
                    {"sentence_id": 0, "begin_time": 1250, "end_time": 2010, "text": "First."},
                    {"sentence_id": 1, "begin_time": 2050, "end_time": 3625, "text": "Second."}
                ]
            },
            "usage": {"duration": 3.8}
        });
        let srt =
            transcription_json_response(&value, "First. Second.", value.get("usage"), "srt", None);
        let srt = axum::body::to_bytes(srt.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&srt).unwrap(),
            "1\n00:00:01,250 --> 00:00:02,010\nFirst.\n\n2\n00:00:02,050 --> 00:00:03,625\nSecond.\n\n"
        );

        let vtt =
            transcription_json_response(&value, "First. Second.", value.get("usage"), "vtt", None);
        let vtt = axum::body::to_bytes(vtt.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&vtt).unwrap(),
            "WEBVTT\n\n00:00:01.250 --> 00:00:02.010\nFirst.\n\n00:00:02.050 --> 00:00:03.625\nSecond.\n\n"
        );
    }

    #[tokio::test]
    async fn ac_004_verbose_transcription_includes_known_or_explicitly_unknown_language() {
        let value = json!({"output":{"text":"hello","sentences":[]},"usage":{"duration":1.0}});
        let response =
            transcription_json_response(&value, "hello", value.get("usage"), "verbose_json", None);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["language"], "unknown");

        let provider_language = json!({"output":{"text":"hola","language":"es"}});
        let response =
            transcription_json_response(&provider_language, "hola", None, "verbose_json", None);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["language"], "es");
        assert!(body.get("duration").is_none());
        assert!(body.get("usage").is_none());
    }

    #[test]
    fn ac_011_upstream_error_text_is_bounded_and_never_echoes_provider_data() {
        let message = safe_upstream_message(StatusCode::BAD_REQUEST);
        for secret in [
            "sk-private-test-key",
            "private.example",
            "secret",
            "audio bytes",
        ] {
            assert!(!message.contains(secret));
        }
        assert!(message.len() <= 160);
    }

    #[test]
    fn ac_011_tts_download_rejects_private_and_credential_bearing_urls() {
        for unsafe_url in [
            "http://127.0.0.1/audio.wav",
            "https://127.0.0.1/audio.wav",
            "https://[::1]/audio.wav",
            "https://user:pass@example.com/audio.wav",
            "https://example.com:8443/audio.wav",
        ] {
            assert!(
                validated_audio_url(unsafe_url).is_err(),
                "must reject unsafe audio URL {unsafe_url}"
            );
        }
        assert!(validated_audio_url(
            "https://audio-bucket.oss-cn-beijing.aliyuncs.com/audio.wav?signature=temporary"
        )
        .is_ok());
    }
}
