use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use bytes::Bytes;
use futures_util::StreamExt;
use std::time::{Duration, Instant};

const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
const VIDEO_TASK_BINDING_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_UPSTREAM_ERROR_SAMPLE_BYTES: usize = 8 * 1024;

const MODEL_FALLBACKS: &[(&str, &str)] = &[
    ("grok-4.7", "Grok 4.7"),
    ("grok-4.3", "Grok 4.3"),
    ("grok-4.1", "Grok 4.1"),
    ("grok-3", "Grok 3"),
    ("grok-imagine-image-2.0", "Grok Imagine Image 2.0"),
    ("grok-imagine-video-1.5", "Grok Imagine Video 1.5"),
    ("grok-imagine-video-1.5-lite", "Grok Imagine Video 1.5 Lite"),
];

#[derive(Clone)]
pub(crate) struct VideoTaskBinding {
    account_key: String,
    model: String,
    created_at: Instant,
}

pub async fn models(State(state): State<crate::AppState>, headers: HeaderMap) -> impl IntoResponse {
    if !crate::check_api_key(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            [("Content-Type", "application/json")],
            crate::source::v1::response::openai_error_body(
                "Invalid proxy API key",
                "authentication_error",
                Some("invalid_api_key"),
            ),
        )
            .into_response();
    }

    let models: Vec<serde_json::Value> = if let Some(account) =
        super::accounts::first_enabled(&state)
    {
        if !account.models.is_empty() {
            account
                .models
                .iter()
                .map(|model| {
                    let (supports_images, supports_video) = media_endpoint_support(&model.model_id);
                    serde_json::json!({
                        "id": model.model_id,
                        "object": "model",
                        "created": 0u64,
                        "owned_by": if model.owned_by.is_empty() { "xai" } else { model.owned_by.as_str() },
                        "display_name": if model.display_name.is_empty() { model.model_id.as_str() } else { model.display_name.as_str() },
                        "aliases": model.aliases,
                        "context_window": model.context_window,
                        "capabilities": model_capabilities(&model.model_id),
                        "endpoint_support": {
                            "images/generations": supports_images,
                            "videos/generations": supports_video,
                            "videos/{task_id}": supports_video
                        }
                    })
                })
                .collect()
        } else {
            fallback_models()
        }
    } else {
        fallback_models()
    };

    axum::Json(serde_json::json!({
        "object": "list",
        "data": models
    }))
    .into_response()
}

pub async fn responses(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if !crate::check_api_key(&state, &headers) {
        crate::release_api_key_budget_before_dispatch(&state);
        return (
            StatusCode::UNAUTHORIZED,
            [("Content-Type", "application/json")],
            crate::source::v1::response::openai_error_body(
                "Invalid proxy API key",
                "authentication_error",
                Some("invalid_api_key"),
            ),
        )
            .into_response();
    }

    let request_value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return (
                StatusCode::BAD_REQUEST,
                [("Content-Type", "application/json")],
                crate::source::v1::response::openai_error_body(
                    "Invalid request body",
                    "invalid_request_error",
                    None,
                ),
            )
                .into_response();
        }
    };

    let model = request_value
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("grok-4.3")
        .to_string();

    let stream = request_value
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let prompt_metrics = crate::prompt_metrics_from_request_value(&request_value);
    let mut payload = serde_json::json!({
        "model": &model,
        "input": request_value.get("input").cloned().unwrap_or(serde_json::Value::Null),
        "store": false,
    });

    if let Some(instructions) = request_value
        .get("instructions")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        payload["instructions"] = serde_json::Value::String(instructions.to_string());
    }

    if let Some(tools) = request_value.get("tools").filter(|v| v.is_array()) {
        payload["tools"] = tools.clone();
        payload["tool_choice"] = serde_json::Value::String("auto".to_string());
        payload["parallel_tool_calls"] = serde_json::Value::Bool(true);
    }

    if stream {
        payload["stream"] = serde_json::Value::Bool(true);
    }

    let payload_body = serde_json::to_string(&payload).unwrap_or_default();
    let accounts = super::accounts::candidate_accounts(&state);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("Content-Type", "application/json")],
            crate::source::v1::response::openai_error_body(
                "No Grok accounts configured",
                "server_error",
                None,
            ),
        )
            .into_response();
    }

    let mut last_error: Option<(StatusCode, String)> = None;
    for (attempt_idx, account) in accounts.iter().enumerate() {
        let context = crate::grok_usage_context(
            account,
            Some(model.clone()),
            "/grok/v1/responses",
            prompt_metrics.clone(),
        );
        if let Err(response) = crate::reserve_api_key_budgets_for_prepared_dispatch(
            &state,
            context.provider_name,
            &context.key,
            payload_body.as_bytes(),
        )
        .await
        {
            return response;
        }
        crate::record_request_started(&state, &context);

        let upstream_base = account
            .api_base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/');
        let upstream_url = format!("{}/responses", upstream_base);

        match state
            .client
            .post(&upstream_url)
            .header(
                "Authorization",
                format!("{} {}", account.token_type, account.access_token),
            )
            .header("Content-Type", "application/json")
            .header(
                "Accept",
                if stream {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .body(payload_body.clone())
            .timeout(Duration::from_secs(180))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let rate_limits = super::auth::extract_rate_limits(resp.headers());
                if !status.is_success() {
                    persist_runtime_metadata(
                        &state,
                        account,
                        Some(model.as_str()),
                        &rate_limits,
                        "after error",
                    );
                    let err_body = resp.text().await.unwrap_or_default();
                    let message = err_body.clone();
                    crate::record_grok_error(&state, &context, &message);
                    if attempt_idx + 1 < accounts.len()
                        && crate::should_retry_account_error(status, &message)
                    {
                        last_error = Some((status, message));
                        continue;
                    }
                    let body_bytes = Bytes::from(err_body);
                    return (
                        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                        [("Content-Type", "application/json")],
                        crate::source::v1::response::upstream_error_to_openai(status, &body_bytes),
                    )
                        .into_response();
                }

                if stream {
                    persist_runtime_metadata(
                        &state,
                        account,
                        Some(model.as_str()),
                        &rate_limits,
                        "",
                    );
                    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, axum::Error>>(16);
                    let state_clone = state.clone();
                    let context_clone = context.clone();
                    let rl_headers = forwarded_ratelimit_headers(resp.headers());
                    let mut upstream: crate::ReqwestByteStream = Box::pin(resp.bytes_stream());
                    let prefix = match crate::read_sse_prelude(
                        &mut upstream,
                        Duration::from_secs(state.cfg.upstream_first_event_timeout_seconds.max(1)),
                    )
                    .await
                    {
                        Ok(prefix) => prefix,
                        Err(message) => {
                            crate::record_grok_error(&state, &context, &message);
                            if attempt_idx + 1 < accounts.len()
                                && crate::should_retry_account_error(
                                    StatusCode::BAD_GATEWAY,
                                    &message,
                                )
                            {
                                last_error = Some((StatusCode::BAD_GATEWAY, message));
                                continue;
                            }
                            return grok_response_error(&message);
                        }
                    };
                    // Construct before spawning so cancellation before the
                    // first poll also finishes the account/budget lifecycle.
                    let mut cleanup = crate::StreamRequestGuard::new(&state, &context);
                    tokio::spawn(async move {
                        let mut chunk_stream: crate::ReqwestByteStream = Box::pin(
                            futures_util::stream::once(async move {
                                Ok::<Bytes, reqwest::Error>(prefix)
                            })
                            .chain(upstream),
                        );
                        let mut buffer = Vec::new();
                        let mut failed = false;
                        loop {
                            let chunk = match next_grok_stream_chunk(&mut chunk_stream, &tx).await {
                                GrokStreamRead::ClientDisconnected => return,
                                GrokStreamRead::Upstream(None) => break,
                                GrokStreamRead::Upstream(Some(chunk)) => chunk,
                            };
                            match chunk {
                                Ok(bytes) => {
                                    buffer.extend_from_slice(&bytes);
                                    if tx.send(Ok(bytes)).await.is_err() {
                                        // Cleanup conservatively charges the
                                        // dispatched input on disconnect.
                                        return;
                                    }
                                }
                                Err(e) => {
                                    let message = format!("Grok stream read failed: {}", e);
                                    let _ = tx.send(Err(axum::Error::new(e))).await;
                                    crate::record_grok_error(
                                        &state_clone,
                                        &context_clone,
                                        &message,
                                    );
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        if !failed {
                            let body_bytes = Bytes::from(buffer);
                            match grok_sse_outcome(&body_bytes) {
                                Ok(Some(usage)) => {
                                    crate::record_grok_success(&state_clone, &context_clone, &usage)
                                }
                                Ok(None) => crate::record_request_completed_with_unknown_usage(
                                    &state_clone,
                                    &context_clone,
                                ),
                                Err(message) => {
                                    crate::record_grok_error(&state_clone, &context_clone, &message)
                                }
                            }
                        }
                        cleanup.finish();
                    });

                    let stream_body = Body::from_stream(rx_stream(rx));
                    let mut response = (
                        StatusCode::OK,
                        [("Content-Type", "text/event-stream")],
                        stream_body,
                    )
                        .into_response();
                    let response_headers = response.headers_mut();
                    for (k, v) in rl_headers {
                        response_headers.insert(k, v);
                    }
                    return response;
                } else {
                    let rl_headers = forwarded_ratelimit_headers(resp.headers());
                    let is_sse = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|value| value.contains("text/event-stream"));
                    let body_bytes = match resp.bytes().await {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            let message = format!("Grok response body failed: {}", error);
                            crate::record_grok_error(&state, &context, &message);
                            return grok_response_error(&message);
                        }
                    };
                    // Some compatible upstreams return SSE even for a
                    // buffered request. Inspect it before converting; an
                    // error envelope must not turn into an empty success.
                    let (body_bytes, unknown_sse_usage) = if is_sse {
                        let usage = match grok_sse_outcome(&body_bytes) {
                            Ok(usage) => usage,
                            Err(message) => {
                                crate::record_grok_error(&state, &context, &message);
                                return grok_response_error(&message);
                            }
                        };
                        (
                            crate::source::v1::response::sse_to_response_json(&body_bytes),
                            usage.is_none(),
                        )
                    } else {
                        (body_bytes, false)
                    };
                    let response_value: serde_json::Value =
                        match serde_json::from_slice(&body_bytes) {
                            Ok(value) => value,
                            Err(_) => {
                                let message = "Grok returned an invalid JSON response";
                                crate::record_grok_error(&state, &context, message);
                                return grok_response_error(message);
                            }
                        };
                    if let Some(message) = crate::sse_error_from_value(&response_value) {
                        crate::record_grok_error(&state, &context, &message);
                        return grok_response_error(&message);
                    }
                    let usage = crate::usage_metrics_from_response_value(&response_value);
                    if unknown_sse_usage {
                        crate::record_request_completed_with_unknown_usage(&state, &context);
                    } else {
                        crate::record_grok_success(&state, &context, &usage);
                    }
                    let effective_model = response_value
                        .get("model")
                        .and_then(|v| v.as_str())
                        .filter(|value| !value.trim().is_empty())
                        .unwrap_or(model.as_str());
                    persist_runtime_metadata(
                        &state,
                        account,
                        Some(effective_model),
                        &rate_limits,
                        "",
                    );
                    let mut response = (
                        StatusCode::OK,
                        [("Content-Type", "application/json")],
                        body_bytes,
                    )
                        .into_response();
                    let response_headers = response.headers_mut();
                    for (k, v) in rl_headers {
                        response_headers.insert(k, v);
                    }
                    return response;
                }
            }
            Err(err) => {
                let message = format!("grok upstream unavailable: {}", err);
                crate::record_grok_error(&state, &context, &message);
                last_error = Some((StatusCode::BAD_GATEWAY, message));
                if attempt_idx + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        }
    }

    let (status, message) = last_error.unwrap_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "All Grok accounts failed".to_string(),
        )
    });
    (
        status,
        [("Content-Type", "application/json")],
        crate::source::v1::response::openai_error_body(
            &format!("All Grok accounts failed; last error: {}", message),
            "server_error",
            None,
        ),
    )
        .into_response()
}

fn grok_response_error(message: &str) -> axum::response::Response {
    (
        StatusCode::BAD_GATEWAY,
        [("Content-Type", "application/json")],
        crate::source::v1::response::openai_error_body(message, "server_error", None),
    )
        .into_response()
}

fn grok_sse_outcome(body: &Bytes) -> Result<Option<crate::UsageMetrics>, String> {
    crate::sse_response_body_outcome(body)
}

enum GrokStreamRead {
    ClientDisconnected,
    Upstream(Option<Result<Bytes, reqwest::Error>>),
}

async fn next_grok_stream_chunk(
    upstream: &mut crate::ReqwestByteStream,
    downstream: &tokio::sync::mpsc::Sender<Result<Bytes, axum::Error>>,
) -> GrokStreamRead {
    tokio::select! {
        // A silent upstream must not keep an abandoned account and its
        // budget hold active until the full upstream read timeout expires.
        biased;
        _ = downstream.closed() => GrokStreamRead::ClientDisconnected,
        chunk = upstream.next() => GrokStreamRead::Upstream(chunk),
    }
}

/// Returns the `x-ratelimit-*` headers from the upstream response, ready to be
/// spread into the axum response tuple so callers can see the live quota on
/// every response.
fn forwarded_ratelimit_headers(
    headers: &reqwest::header::HeaderMap,
) -> Vec<(axum::http::HeaderName, axum::http::HeaderValue)> {
    let mut out = Vec::new();
    for (name, value) in headers.iter() {
        let n = name.as_str().to_ascii_lowercase();
        if n.starts_with("x-ratelimit-") {
            if let (Ok(aname), Ok(avalue)) = (
                axum::http::HeaderName::from_bytes(name.as_str().as_bytes()),
                axum::http::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                out.push((aname, avalue));
            }
        }
    }
    out
}

fn persist_runtime_metadata(
    state: &crate::AppState,
    account: &super::accounts::GrokAccount,
    effective_model: Option<&str>,
    rate_limits: &[super::auth::GrokRateLimitInfo],
    context: &str,
) {
    match super::auth::persist_runtime_metadata(
        &state.cfg,
        account.file_name.as_deref(),
        effective_model,
        rate_limits,
    ) {
        Ok(()) => super::accounts::update_runtime_metadata(
            state,
            account.file_name.as_deref(),
            effective_model,
            rate_limits,
        ),
        Err(err) => tracing::warn!(
            "failed to persist Grok runtime metadata {}: {}",
            context,
            err
        ),
    }
}

/// Forwards `POST /v1/images/generations` to `POST {account.api_base_url}/images/generations`.
pub async fn image_generations(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    proxy_simple(&state, &headers, &body, "images/generations").await
}

/// Forwards `POST /v1/videos/generations` to `POST {account.api_base_url}/videos/generations`.
pub async fn video_generations(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    proxy_simple(&state, &headers, &body, "videos/generations").await
}

pub async fn video_status(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    task_id: &str,
) -> axum::response::Response {
    if !crate::check_api_key(&state, &headers) {
        crate::release_api_key_budget_before_dispatch(&state);
        return grok_media_error(StatusCode::UNAUTHORIZED, "Invalid proxy API key");
    }
    if !is_safe_video_request_id(task_id) {
        return grok_media_error(StatusCode::BAD_REQUEST, "invalid Grok video request id");
    }

    let binding = state.grok_video_tasks.lock().unwrap().get(task_id).cloned();
    let accounts = grok_accounts_for_video_task(&state, binding.as_ref());
    if accounts.is_empty() {
        return grok_media_error(
            StatusCode::NOT_FOUND,
            "Grok video task was not found for an enabled account",
        );
    }

    let mut last_not_found = false;
    for account in accounts {
        let base = account
            .api_base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/');
        let url = format!("{}/videos/{}", base, task_id);
        let response = match state
            .client
            .get(&url)
            .header(
                "Authorization",
                format!("{} {}", account.token_type, account.access_token),
            )
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(60))
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => {
                return grok_media_error(
                    StatusCode::BAD_GATEWAY,
                    crate::source::v1::response::safe_upstream_error_message(
                        StatusCode::BAD_GATEWAY,
                    ),
                );
            }
        };
        let status = response.status();
        if !status.is_success() {
            if binding.is_none() && matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN)
            {
                last_not_found = true;
                continue;
            }
            return (
                status,
                [("Content-Type", "application/json")],
                crate::source::v1::response::upstream_error_to_openai(status, &Bytes::new()),
            )
                .into_response();
        }
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(_) => {
                return grok_media_error(
                    StatusCode::BAD_GATEWAY,
                    crate::source::v1::response::safe_upstream_error_message(
                        StatusCode::BAD_GATEWAY,
                    ),
                );
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(err) => {
                return grok_media_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("invalid Grok video status response: {}", err),
                )
            }
        };
        if grok_media_provider_error(&value) {
            return grok_media_error(StatusCode::BAD_GATEWAY, "Grok video status request failed");
        }
        return match translate_grok_video_status(
            value,
            task_id,
            binding.as_ref().map(|binding| binding.model.as_str()),
        ) {
            Ok(value) => axum::Json(value).into_response(),
            Err(message) => grok_media_error(StatusCode::BAD_GATEWAY, &message),
        };
    }

    if last_not_found {
        return (
            StatusCode::NOT_FOUND,
            [("Content-Type", "application/json")],
            crate::source::v1::response::upstream_error_to_openai(
                StatusCode::NOT_FOUND,
                &Bytes::new(),
            ),
        )
            .into_response();
    }
    grok_media_error(StatusCode::NOT_FOUND, "Grok video task was not found")
}

async fn proxy_simple(
    state: &crate::AppState,
    headers: &HeaderMap,
    body: &Bytes,
    upstream_suffix: &str,
) -> axum::response::Response {
    if !crate::check_api_key(&state, headers) {
        crate::release_api_key_budget_before_dispatch(state);
        return (
            StatusCode::UNAUTHORIZED,
            [("Content-Type", "application/json")],
            crate::source::v1::response::openai_error_body(
                "Invalid proxy API key",
                "authentication_error",
                Some("invalid_api_key"),
            ),
        )
            .into_response();
    }

    let parsed_body: Option<serde_json::Value> =
        match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(value) if value.is_object() => Some(value),
            _ => {
                crate::release_api_key_budget_before_dispatch(state);
                return (
                    StatusCode::BAD_REQUEST,
                    [("Content-Type", "application/json")],
                    crate::source::v1::response::openai_error_body(
                        "Request body must be a JSON object",
                        "invalid_request_error",
                        None,
                    ),
                )
                    .into_response();
            }
        };
    let model = parsed_body
        .as_ref()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_string));
    let media_model = model.as_deref().map(str::trim).unwrap_or_default();
    if media_model.is_empty() {
        crate::release_api_key_budget_before_dispatch(state);
        return grok_media_error(
            StatusCode::BAD_REQUEST,
            "Grok media requests require a model",
        );
    }
    let model_supported = match upstream_suffix {
        "images/generations" => supports_image_generation(media_model),
        "videos/generations" => supports_video_generation(media_model),
        _ => false,
    };
    if !model_supported {
        crate::release_api_key_budget_before_dispatch(state);
        return grok_media_error(
            StatusCode::BAD_REQUEST,
            &format!(
                "Grok model '{}' does not support {}",
                media_model, upstream_suffix
            ),
        );
    }
    let prompt_metrics = parsed_body
        .as_ref()
        .map(crate::prompt_metrics_from_request_value)
        .unwrap_or_default();

    let accounts = super::accounts::candidate_accounts(state);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(state);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("Content-Type", "application/json")],
            crate::source::v1::response::openai_error_body(
                "No Grok accounts configured",
                "server_error",
                None,
            ),
        )
            .into_response();
    }

    let mut last_error: Option<(StatusCode, String)> = None;
    for (attempt_idx, account) in accounts.iter().enumerate() {
        let upstream_base = account
            .api_base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/');
        let upstream_url = format!("{}/{}", upstream_base, upstream_suffix);
        let context = crate::grok_usage_context(
            account,
            model.clone(),
            &format!("/grok/v1/{}", upstream_suffix),
            prompt_metrics.clone(),
        );
        if let Err(response) = crate::reserve_api_key_budgets_for_prepared_dispatch(
            state,
            context.provider_name,
            &context.key,
            body,
        )
        .await
        {
            return response;
        }
        crate::record_request_started(state, &context);

        match state
            .client
            .post(&upstream_url)
            .header(
                "Authorization",
                format!("{} {}", account.token_type, account.access_token),
            )
            .header("Content-Type", "application/json")
            .body(body.to_vec())
            .timeout(Duration::from_secs(180))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let rate_limits = super::auth::extract_rate_limits(resp.headers());
                if !status.is_success() {
                    persist_runtime_metadata(
                        state,
                        account,
                        model.as_deref(),
                        &rate_limits,
                        "after error",
                    );
                    let err_body = if matches!(
                        status,
                        StatusCode::BAD_REQUEST | StatusCode::PAYMENT_REQUIRED
                    ) {
                        tokio::time::timeout(Duration::from_secs(2), bounded_error_sample(resp))
                            .await
                            .unwrap_or_default()
                    } else {
                        Bytes::new()
                    };
                    let retry_message = String::from_utf8_lossy(&err_body);
                    let retry = attempt_idx + 1 < accounts.len()
                        && crate::should_retry_account_error(status, &retry_message);
                    let safe_message =
                        crate::source::v1::response::safe_upstream_error_message(status);
                    crate::record_grok_error(state, &context, safe_message);
                    if retry {
                        last_error = Some((status, safe_message.to_string()));
                        continue;
                    }
                    let body_bytes = Bytes::from(err_body);
                    return (
                        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                        [("Content-Type", "application/json")],
                        crate::source::v1::response::upstream_error_to_openai(status, &body_bytes),
                    )
                        .into_response();
                }
                persist_runtime_metadata(state, account, model.as_deref(), &rate_limits, "");
                let rl_headers = forwarded_ratelimit_headers(resp.headers());
                let mut body_bytes = match resp.bytes().await {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        let message = crate::source::v1::response::safe_upstream_error_message(
                            StatusCode::BAD_GATEWAY,
                        );
                        crate::record_grok_error(state, &context, message);
                        return (
                            StatusCode::BAD_GATEWAY,
                            [("Content-Type", "application/json")],
                            crate::source::v1::response::openai_error_body(
                                &message,
                                "server_error",
                                None,
                            ),
                        )
                            .into_response();
                    }
                };
                if serde_json::from_slice::<serde_json::Value>(&body_bytes)
                    .ok()
                    .as_ref()
                    .is_some_and(grok_media_provider_error)
                {
                    let message = "Grok media generation failed";
                    crate::record_grok_error(state, &context, message);
                    return grok_media_error(StatusCode::BAD_GATEWAY, message);
                }
                if upstream_suffix == "videos/generations" {
                    let Some(request_id) = grok_video_request_id(&body_bytes) else {
                        let message = "Grok video response did not include a valid request_id";
                        crate::record_grok_error(state, &context, message);
                        return grok_media_error(StatusCode::BAD_GATEWAY, message);
                    };
                    remember_video_task(state, &request_id, account, media_model);
                    body_bytes =
                        normalize_video_generation_response(&body_bytes, &request_id, media_model);
                }
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                    let usage = crate::usage_metrics_from_response_value(&value);
                    crate::record_grok_success(state, &context, &usage);
                } else {
                    // A 2xx media response may omit the normal JSON usage
                    // shape. It has already reached Grok, so settle its
                    // managed-key input hold conservatively now.
                    crate::record_request_completed_with_unknown_usage(state, &context);
                }
                let mut response = (
                    StatusCode::OK,
                    [("Content-Type", "application/json")],
                    body_bytes,
                )
                    .into_response();
                let h = response.headers_mut();
                for (k, v) in rl_headers {
                    h.insert(k, v);
                }
                return response;
            }
            Err(_) => {
                let message = crate::source::v1::response::safe_upstream_error_message(
                    StatusCode::BAD_GATEWAY,
                );
                crate::record_grok_error(state, &context, message);
                last_error = Some((StatusCode::BAD_GATEWAY, message.to_string()));
                if attempt_idx + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        }
    }

    let (status, message) = last_error.unwrap_or_else(|| {
        (
            StatusCode::BAD_GATEWAY,
            "All Grok accounts failed".to_string(),
        )
    });
    (
        status,
        [("Content-Type", "application/json")],
        crate::source::v1::response::openai_error_body(
            &format!("All Grok accounts failed; last error: {}", message),
            "server_error",
            None,
        ),
    )
        .into_response()
}

async fn bounded_error_sample(response: reqwest::Response) -> Bytes {
    let mut stream = response.bytes_stream();
    let mut sample = Vec::with_capacity(MAX_UPSTREAM_ERROR_SAMPLE_BYTES);
    while sample.len() < MAX_UPSTREAM_ERROR_SAMPLE_BYTES {
        let Some(Ok(chunk)) = stream.next().await else {
            break;
        };
        let remaining = MAX_UPSTREAM_ERROR_SAMPLE_BYTES - sample.len();
        let take = remaining.min(chunk.len());
        sample.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Bytes::from(sample)
}

fn rx_stream(
    mut rx: tokio::sync::mpsc::Receiver<Result<Bytes, axum::Error>>,
) -> impl futures_util::Stream<Item = Result<Bytes, axum::Error>> {
    async_stream::stream! {
        while let Some(chunk) = rx.recv().await {
            yield chunk;
        }
    }
}

fn fallback_models() -> Vec<serde_json::Value> {
    MODEL_FALLBACKS
        .iter()
        .map(|(id, name)| {
            let (supports_images, supports_video) = media_endpoint_support(id);
            serde_json::json!({
                "id": id,
                "object": "model",
                "created": 0u64,
                "owned_by": "xai",
                "display_name": name,
                "capabilities": model_capabilities(id),
                "endpoint_support": {
                    "images/generations": supports_images,
                    "videos/generations": supports_video,
                    "videos/{task_id}": supports_video
                }
            })
        })
        .collect()
}

fn supports_image_generation(model: &str) -> bool {
    model == "grok-imagine-image-2.0"
}

fn supports_video_generation(model: &str) -> bool {
    matches!(
        model,
        "grok-imagine-video-1.5" | "grok-imagine-video-1.5-lite"
    )
}

fn grok_media_provider_error(value: &serde_json::Value) -> bool {
    value.get("error").is_some_and(|error| !error.is_null())
}

fn media_endpoint_support(model: &str) -> (bool, bool) {
    (
        supports_image_generation(model),
        supports_video_generation(model),
    )
}

fn model_capabilities(model: &str) -> &'static [&'static str] {
    if supports_image_generation(model) {
        &["images"]
    } else if supports_video_generation(model) {
        &["video"]
    } else {
        &["chat", "text"]
    }
}

fn grok_media_error(status: StatusCode, message: &str) -> axum::response::Response {
    let error_type = if status == StatusCode::UNAUTHORIZED {
        "authentication_error"
    } else if status == StatusCode::TOO_MANY_REQUESTS {
        "rate_limit_error"
    } else if status.is_client_error() {
        "invalid_request_error"
    } else {
        "server_error"
    };
    (
        status,
        [("Content-Type", "application/json")],
        crate::source::v1::response::openai_error_body(message, error_type, None),
    )
        .into_response()
}

fn grok_video_request_id(body: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let id = value
        .get("request_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| is_safe_video_request_id(value))?;
    Some(id.to_string())
}

fn is_safe_video_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn normalize_video_generation_response(body: &[u8], request_id: &str, model: &str) -> Bytes {
    let mut value =
        serde_json::from_slice::<serde_json::Value>(body).unwrap_or_else(|_| serde_json::json!({}));
    let provider_status = value
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("pending")
        .to_string();
    value["id"] = serde_json::Value::String(request_id.to_string());
    value["task_id"] = serde_json::Value::String(request_id.to_string());
    value["object"] = serde_json::Value::String("video".to_string());
    value["model"] = serde_json::Value::String(model.to_string());
    value["provider"] = serde_json::Value::String("grok".to_string());
    value["provider_status"] = serde_json::Value::String(provider_status);
    value["status"] = serde_json::Value::String("queued".to_string());
    value["status_url"] =
        serde_json::Value::String(format!("/v1/videos/{}?provider=grk", request_id));
    Bytes::from(serde_json::to_vec(&value).unwrap_or_default())
}

fn translate_grok_video_status(
    mut value: serde_json::Value,
    request_id: &str,
    bound_model: Option<&str>,
) -> Result<serde_json::Value, String> {
    if !value.is_object() {
        return Err("Grok video status response was not a JSON object".to_string());
    }
    let provider_status = value
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("pending")
        .to_string();
    let status = match provider_status.as_str() {
        "done" | "completed" | "succeeded" => "completed",
        "failed" | "expired" | "cancelled" => "failed",
        "pending" | "queued" => "queued",
        "processing" | "running" | "in_progress" => "in_progress",
        _ => "in_progress",
    };
    if status == "failed" {
        return Ok(serde_json::json!({
            "id": request_id,
            "task_id": request_id,
            "object": "video",
            "provider": "grok",
            "model": bound_model,
            "provider_status": provider_status,
            "status": status,
            "status_url": format!("/v1/videos/{}?provider=grk", request_id),
            "error": "Video generation failed"
        }));
    }
    value["id"] = serde_json::Value::String(request_id.to_string());
    value["task_id"] = serde_json::Value::String(request_id.to_string());
    value["object"] = serde_json::Value::String("video".to_string());
    value["provider"] = serde_json::Value::String("grok".to_string());
    value["provider_status"] = serde_json::Value::String(provider_status);
    value["status"] = serde_json::Value::String(status.to_string());
    value["status_url"] =
        serde_json::Value::String(format!("/v1/videos/{}?provider=grk", request_id));
    if let Some(model) = bound_model {
        value["model"] = serde_json::Value::String(model.to_string());
    }
    let video_url = value
        .pointer("/video/url")
        .or_else(|| value.get("url"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if let Some(url) = video_url {
        value["url"] = serde_json::Value::String(url.to_string());
    }
    Ok(value)
}

fn remember_video_task(
    state: &crate::AppState,
    request_id: &str,
    account: &super::accounts::GrokAccount,
    model: &str,
) {
    let mut tasks = state.grok_video_tasks.lock().unwrap();
    tasks.retain(|_, task| task.created_at.elapsed() < VIDEO_TASK_BINDING_TTL);
    tasks.insert(
        request_id.to_string(),
        VideoTaskBinding {
            account_key: crate::grok_stats_key(account),
            model: model.to_string(),
            created_at: Instant::now(),
        },
    );
}

pub(crate) fn has_video_task_binding(state: &crate::AppState, request_id: &str) -> bool {
    let mut tasks = state.grok_video_tasks.lock().unwrap();
    tasks.retain(|_, task| task.created_at.elapsed() < VIDEO_TASK_BINDING_TTL);
    tasks.contains_key(request_id)
}

fn grok_accounts_for_video_task(
    state: &crate::AppState,
    binding: Option<&VideoTaskBinding>,
) -> Vec<super::accounts::GrokAccount> {
    if let Some(binding) = binding {
        return state
            .grok_accounts
            .lock()
            .unwrap()
            .iter()
            .find(|account| {
                account.enabled && crate::grok_stats_key(account) == binding.account_key
            })
            .cloned()
            .into_iter()
            .collect();
    }
    super::accounts::candidate_accounts(state)
}

#[cfg(test)]
mod tests {
    use super::{
        fallback_models, grok_sse_outcome, media_endpoint_support, next_grok_stream_chunk,
        supports_image_generation, supports_video_generation, translate_grok_video_status,
        GrokStreamRead, DEFAULT_BASE_URL,
    };
    use bytes::Bytes;

    #[test]
    fn grok_responses_url_matches_xai_docs() {
        let upstream_url = format!("{}/responses", DEFAULT_BASE_URL.trim_end_matches('/'));
        assert_eq!(upstream_url, "https://api.x.ai/v1/responses");
    }

    #[test]
    fn ac_007_grok_catalog_limits_media_capabilities_to_media_models() {
        assert_eq!(
            media_endpoint_support("grok-imagine-image-2.0"),
            (true, false)
        );
        assert_eq!(
            media_endpoint_support("grok-imagine-video-1.5"),
            (false, true)
        );
        assert_eq!(media_endpoint_support("grok-4.7"), (false, false));
        assert!(supports_image_generation("grok-imagine-image-2.0"));
        assert!(supports_video_generation("grok-imagine-video-1.5-lite"));
        assert!(!supports_image_generation("grok-imagine-image-2.1"));
        assert!(!supports_video_generation("grok-imagine-video-2.0"));

        let models = fallback_models();
        let chat = models
            .iter()
            .find(|model| model["id"] == "grok-4.7")
            .unwrap();
        let image = models
            .iter()
            .find(|model| model["id"] == "grok-imagine-image-2.0")
            .unwrap();
        assert_eq!(chat["endpoint_support"]["images/generations"], false);
        assert_eq!(chat["endpoint_support"]["videos/generations"], false);
        assert_eq!(image["endpoint_support"]["images/generations"], true);
        assert_eq!(image["endpoint_support"]["videos/generations"], false);
    }

    #[test]
    fn ac_007_grok_video_status_normalizes_terminal_state_and_preserves_video_url() {
        let output = translate_grok_video_status(
            serde_json::json!({
                "request_id":"video_123",
                "status":"done",
                "video":{"url":"https://video.example.test/output.mp4"}
            }),
            "video_123",
            Some("grok-imagine-video-1.5"),
        )
        .unwrap();
        assert_eq!(output["status"], "completed");
        assert_eq!(output["provider_status"], "done");
        assert_eq!(output["url"], "https://video.example.test/output.mp4");
        assert_eq!(output["status_url"], "/v1/videos/video_123?provider=grk");
    }

    #[test]
    fn ac_011_grok_media_provider_errors_are_recognized_without_echoing_them() {
        let value = serde_json::json!({"error":{"message":"secret provider detail"}});
        assert!(super::grok_media_provider_error(&value));

        let output = translate_grok_video_status(
            serde_json::json!({
                "request_id":"video_123",
                "status":"failed",
                "error":{"message":"secret provider detail"}
            }),
            "video_123",
            Some("grok-imagine-video-1.5"),
        )
        .unwrap();
        let serialized = serde_json::to_string(&output).unwrap();
        assert!(serialized.contains("Video generation failed"));
        assert!(!serialized.contains("secret provider detail"));
    }

    #[test]
    fn sse_accounting_grok_terminal_error_then_done_cannot_be_success() {
        let body = Bytes::from_static(
            b"data:{\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\nevent:error\ndata:{\"message\":\"upstream rejected request\"}\n\ndata:[DONE]\n\n",
        );
        assert_eq!(
            grok_sse_outcome(&body).err().as_deref(),
            Some("upstream rejected request")
        );
    }

    #[test]
    fn sse_accounting_grok_eof_without_terminal_event_is_a_failure() {
        let body = Bytes::from_static(
            b"data:{\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        );
        assert!(grok_sse_outcome(&body).is_err());
        assert!(grok_sse_outcome(&Bytes::new()).is_err());
    }

    #[test]
    fn sse_accounting_grok_completed_preserves_no_space_usage() {
        let body = Bytes::from_static(
            b"event:response.completed\r\ndata:{\"response\":{\"error\":null,\"usage\":{\"input_tokens\":17,\"output_tokens\":3}}}\r\n\r\n",
        );
        let usage = grok_sse_outcome(&body).unwrap().unwrap();
        assert_eq!(usage.input_tokens, 17);
        assert_eq!(usage.output_tokens, 3);
    }

    #[test]
    fn sse_accounting_grok_done_without_usage_remains_unknown() {
        assert!(grok_sse_outcome(&Bytes::from_static(b"data:[DONE]\n\n"))
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn sse_accounting_grok_disconnect_interrupts_silent_upstream() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut upstream: crate::ReqwestByteStream = Box::pin(futures_util::stream::pending());
        let worker = tokio::spawn(async move { next_grok_stream_chunk(&mut upstream, &tx).await });
        tokio::task::yield_now().await;
        drop(rx);

        let result = tokio::time::timeout(std::time::Duration::from_millis(250), worker)
            .await
            .expect("client disconnect must not wait for another upstream chunk")
            .unwrap();
        assert!(matches!(result, GrokStreamRead::ClientDisconnected));
    }
}
