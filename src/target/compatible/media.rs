use super::accounts::{self, CompatibleAccount, Service};
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

const IMAGE_PATH: &str = "images/generations";
const VIDEO_PATH: &str = "videos/generations";
const IMAGE_RESOURCE: &str = "aigc/multimodal-generation/generation";
const VIDEO_RESOURCE: &str = "aigc/video-generation/video-synthesis";
const VIDEO_TASK_BINDING_TTL: i64 = 7 * 24 * 60 * 60;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Keeps a submitted Wan task tied to the account that created it, so polling
/// uses the same credentials and provider origin.
#[derive(Clone)]
pub(crate) struct VideoTaskBinding {
    pub account_key: String,
    pub model: String,
    pub created_at: i64,
    pub duration: Option<i64>,
}

pub(crate) fn has_video_task_binding(state: &crate::AppState, task_id: &str) -> bool {
    if !is_safe_task_id(task_id) {
        return false;
    }
    let now = chrono::Utc::now().timestamp();
    let mut tasks = state.compatible_video_tasks.lock().unwrap();
    tasks.retain(|_, binding| now.saturating_sub(binding.created_at) <= VIDEO_TASK_BINDING_TTL);
    tasks.contains_key(task_id)
}

pub async fn image_generations(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !crate::check_api_key(&state, &headers) {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::UNAUTHORIZED, "Invalid gateway API key");
    }
    let raw: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        _ => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, "Invalid JSON body");
        }
    };
    let (model, payload, response_format) = match build_image_payload(&raw) {
        Ok(result) => result,
        Err(message) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, message);
        }
    };
    let accounts = media_accounts(&state, &model, IMAGE_PATH);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::SERVICE_UNAVAILABLE,
            "No enabled Qwen media account offers this image model",
        );
    }

    let context = |account: &CompatibleAccount| {
        crate::compatible_usage_context(
            account,
            Some(model.clone()),
            "/compatible/images/generations",
            crate::prompt_metrics_from_request_value(&raw),
        )
    };
    let mut last_error = None;
    for (index, account) in accounts.iter().enumerate() {
        let mut reservation = AccountReservationGuard::new(&state, account, index == 0);
        let url = match qwen_endpoint(account, IMAGE_RESOURCE) {
            Ok(url) => url,
            Err(message) => {
                crate::release_api_key_budget_before_dispatch(&state);
                return error(&state, StatusCode::BAD_REQUEST, message);
            }
        };
        let usage_context = context(account);
        if let Err(response) =
            crate::api_key_quota_runtime::reserve_api_key_budgets_for_prepared_dispatch(
                &state,
                usage_context.provider_name,
                &usage_context.key,
                &serde_json::to_vec(&payload).unwrap_or_default(),
            )
            .await
        {
            return response;
        }
        crate::record_request_started(&state, &usage_context);
        reservation.dispatch_started();
        let mut usage = UsageGuard::new(state.clone(), usage_context);
        let upstream = state
            .client
            .post(url)
            .bearer_auth(account.api_key.trim())
            .header(header::CONTENT_TYPE, "application/json")
            .json(&payload)
            .timeout(Duration::from_secs(610))
            .send()
            .await;
        let response = match upstream {
            Ok(response) => response,
            Err(_) => {
                let message = "Qwen image connection failed";
                usage.fail(message);
                last_error = Some((StatusCode::BAD_GATEWAY, message.to_string()));
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        let status = response.status();
        if !status.is_success() {
            let message = safe_upstream_message("image", status);
            usage.fail(&message);
            if index + 1 < accounts.len() && crate::should_retry_account_error(status, &message) {
                last_error = Some((status, message));
                continue;
            }
            return error(&state, status, message);
        }
        let value = match response.json::<Value>().await {
            Ok(value) => value,
            Err(_) => {
                let message = "Qwen returned invalid image JSON";
                usage.fail(message);
                return error(&state, StatusCode::BAD_GATEWAY, message);
            }
        };
        if provider_error_envelope(&value) {
            let message = "Qwen image request returned an error";
            usage.fail(message);
            return error(&state, StatusCode::BAD_GATEWAY, message);
        }
        let urls = match image_urls(&value) {
            Ok(urls) => urls,
            Err(message) => {
                usage.fail(message);
                return error(&state, StatusCode::BAD_GATEWAY, message);
            }
        };
        let mut data = Vec::with_capacity(urls.len());
        for image_url in urls {
            let item = if response_format == "b64_json" {
                match image_as_base64(&image_url).await {
                    Ok(base64) => json!({"b64_json":base64}),
                    Err(message) => {
                        usage.fail(message);
                        return error(&state, StatusCode::BAD_GATEWAY, message);
                    }
                }
            } else {
                let url = match safe_image_url(&image_url) {
                    Ok(url) => url,
                    Err(message) => {
                        usage.fail(message);
                        return error(&state, StatusCode::BAD_GATEWAY, message);
                    }
                };
                json!({"url":url})
            };
            data.push(item);
        }
        usage.succeed(value.get("usage"));
        return (
            StatusCode::OK,
            axum::Json(json!({"created":chrono::Utc::now().timestamp(),"data":data})),
        )
            .into_response();
    }
    let (status, message) = last_error.unwrap_or((
        StatusCode::BAD_GATEWAY,
        "Qwen image request failed".to_string(),
    ));
    error(&state, status, message)
}

pub async fn video_generations(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !crate::check_api_key(&state, &headers) {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(&state, StatusCode::UNAUTHORIZED, "Invalid gateway API key");
    }
    let raw: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        _ => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, "Invalid JSON body");
        }
    };
    let (model, payload, duration) = match build_video_payload(&raw) {
        Ok(result) => result,
        Err(message) => {
            crate::release_api_key_budget_before_dispatch(&state);
            return error(&state, StatusCode::BAD_REQUEST, message);
        }
    };
    let accounts = media_accounts(&state, &model, VIDEO_PATH);
    if accounts.is_empty() {
        crate::release_api_key_budget_before_dispatch(&state);
        return error(
            &state,
            StatusCode::SERVICE_UNAVAILABLE,
            "No enabled Qwen media account offers this video model",
        );
    }
    let request_prompt = crate::prompt_metrics_from_request_value(&raw);
    let mut last_error = None;
    for (index, account) in accounts.iter().enumerate() {
        let mut reservation = AccountReservationGuard::new(&state, account, index == 0);
        let url = match qwen_endpoint(account, VIDEO_RESOURCE) {
            Ok(url) => url,
            Err(message) => {
                crate::release_api_key_budget_before_dispatch(&state);
                return error(&state, StatusCode::BAD_REQUEST, message);
            }
        };
        let usage_context = crate::compatible_usage_context(
            account,
            Some(model.clone()),
            "/compatible/videos/generations",
            request_prompt.clone(),
        );
        if let Err(response) =
            crate::api_key_quota_runtime::reserve_api_key_budgets_for_prepared_dispatch(
                &state,
                usage_context.provider_name,
                &usage_context.key,
                &serde_json::to_vec(&payload).unwrap_or_default(),
            )
            .await
        {
            return response;
        }
        crate::record_request_started(&state, &usage_context);
        reservation.dispatch_started();
        let mut usage = UsageGuard::new(state.clone(), usage_context);
        let upstream = state
            .client
            .post(url)
            .bearer_auth(account.api_key.trim())
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-DashScope-Async", "enable")
            .json(&payload)
            .timeout(Duration::from_secs(180))
            .send()
            .await;
        let response = match upstream {
            Ok(response) => response,
            Err(_) => {
                let message = "Qwen video connection failed";
                usage.fail(message);
                last_error = Some((StatusCode::BAD_GATEWAY, message.to_string()));
                if index + 1 < accounts.len() {
                    continue;
                }
                break;
            }
        };
        let status = response.status();
        if !status.is_success() {
            let message = safe_upstream_message("video", status);
            usage.fail(&message);
            if index + 1 < accounts.len() && crate::should_retry_account_error(status, &message) {
                last_error = Some((status, message));
                continue;
            }
            return error(&state, status, message);
        }
        let value = match response.json::<Value>().await {
            Ok(value) => value,
            Err(_) => {
                let message = "Qwen returned invalid video JSON";
                usage.fail(message);
                return error(&state, StatusCode::BAD_GATEWAY, message);
            }
        };
        if provider_error_envelope(&value) {
            let message = "Qwen video request returned an error";
            usage.fail(message);
            return error(&state, StatusCode::BAD_GATEWAY, message);
        }
        let Some(task_id) = value
            .pointer("/output/task_id")
            .and_then(Value::as_str)
            .filter(|value| is_safe_task_id(value))
        else {
            let message = "Qwen video response did not include a valid task ID";
            usage.fail(message);
            return error(&state, StatusCode::BAD_GATEWAY, message);
        };
        remember_video_task(&state, task_id, account, &model, duration);
        usage.succeed(value.get("usage"));
        let created_at = chrono::Utc::now().timestamp();
        return (
            StatusCode::OK,
            axum::Json(json!({
                "id":task_id,
                "object":"video",
                "status":"queued",
                "provider_status":value.pointer("/output/task_status").and_then(Value::as_str).unwrap_or("PENDING"),
                "model":model,
                "provider":qwen_account_provider_name(account.service),
                "task_id":task_id,
                "status_url":format!("/v1/videos/{task_id}?provider=cmp"),
                "created_at":created_at,
                "seconds":duration
            })),
        )
            .into_response();
    }
    let (status, message) = last_error.unwrap_or((
        StatusCode::BAD_GATEWAY,
        "Qwen video request failed".to_string(),
    ));
    error(&state, status, message)
}

pub async fn video_status(
    State(state): State<crate::AppState>,
    headers: HeaderMap,
    task_id: &str,
) -> Response {
    if !crate::check_api_key(&state, &headers) {
        return error(&state, StatusCode::UNAUTHORIZED, "Invalid gateway API key");
    }
    if !is_safe_task_id(task_id) {
        return error(
            &state,
            StatusCode::BAD_REQUEST,
            "invalid Qwen video task ID",
        );
    }
    let binding = state
        .compatible_video_tasks
        .lock()
        .unwrap()
        .get(task_id)
        .cloned()
        .filter(|binding| {
            chrono::Utc::now()
                .timestamp()
                .saturating_sub(binding.created_at)
                <= VIDEO_TASK_BINDING_TTL
        });
    let accounts = accounts_for_video_task(&state, binding.as_ref());
    if accounts.is_empty() {
        return error(
            &state,
            StatusCode::NOT_FOUND,
            "Qwen video task was not found for an enabled account",
        );
    }
    let mut last_not_found = false;
    for (account, reserved) in accounts {
        let _reservation = AccountReservationGuard::new(&state, &account, reserved);
        let Some(base) = account.qwen_media_origin() else {
            continue;
        };
        let url = format!("{base}/api/v1/tasks/{task_id}");
        let response = match state
            .client
            .get(url)
            .bearer_auth(account.api_key.trim())
            .header(header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(60))
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => {
                return error(
                    &state,
                    StatusCode::BAD_GATEWAY,
                    "Qwen video status request failed",
                )
            }
        };
        let status = response.status();
        if !status.is_success() {
            if binding.is_none()
                && matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST
                )
            {
                last_not_found = true;
                continue;
            }
            return error(
                &state,
                status,
                safe_upstream_message("video status", status),
            );
        }
        let value = match response.json::<Value>().await {
            Ok(value) => value,
            Err(_) => {
                return error(
                    &state,
                    StatusCode::BAD_GATEWAY,
                    "Qwen returned invalid video status JSON",
                )
            }
        };
        if provider_error_envelope(&value) {
            return error(
                &state,
                StatusCode::BAD_GATEWAY,
                "Qwen video status request returned an error",
            );
        }
        let model = binding
            .as_ref()
            .map(|binding| binding.model.as_str())
            .unwrap_or("wan3.0-video");
        let created_at = binding.as_ref().map(|binding| binding.created_at);
        let duration = binding.as_ref().and_then(|binding| binding.duration);
        let output = match translate_video_status(
            &value,
            task_id,
            model,
            created_at,
            duration,
            account.service,
        ) {
            Ok(output) => output,
            Err(message) => return error(&state, StatusCode::BAD_GATEWAY, message),
        };
        return (StatusCode::OK, axum::Json(output)).into_response();
    }
    if last_not_found {
        return error(
            &state,
            StatusCode::NOT_FOUND,
            "Qwen video task was not found",
        );
    }
    error(
        &state,
        StatusCode::NOT_FOUND,
        "Qwen video task was not found",
    )
}

fn build_image_payload(raw: &Value) -> Result<(String, Value, String), String> {
    let model = selected_model(raw, IMAGE_PATH)?;
    if [
        "image",
        "images",
        "input_image",
        "input_reference",
        "reference_image",
        "media",
    ]
    .iter()
    .any(|field| raw.get(field).is_some())
    {
        return Err("Qwen image generation currently accepts text prompts only".to_string());
    }
    let prompt = raw
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| "image prompt is required".to_string())?;
    if prompt.chars().count() > 10_000 {
        return Err("image prompt must not exceed 10000 characters".to_string());
    }
    let response_format = optional_string(raw, "response_format")?.unwrap_or("url");
    if !matches!(response_format, "url" | "b64_json") {
        return Err("response_format must be url or b64_json".to_string());
    }
    let mut parameters = serde_json::Map::new();
    if let Some(size) = optional_string(raw, "size")? {
        parameters.insert("size".into(), json!(normalize_image_size(&model, size)?));
    }
    if let Some(n) = raw.get("n") {
        let n = n
            .as_u64()
            .ok_or_else(|| "n must be a positive integer".to_string())?;
        let max = if model == "qwen-image-3.0-pro" { 6 } else { 4 };
        if !(1..=max).contains(&n) {
            return Err(format!(
                "n must be between 1 and {max} for this image model"
            ));
        }
        parameters.insert("n".into(), json!(n));
    }
    if let Some(seed) = raw.get("seed") {
        let seed = seed
            .as_u64()
            .filter(|seed| *seed <= 2_147_483_647)
            .ok_or_else(|| "seed must be an integer from 0 to 2147483647".to_string())?;
        parameters.insert("seed".into(), json!(seed));
    }
    if let Some(watermark) = raw.get("watermark") {
        let watermark = watermark
            .as_bool()
            .ok_or_else(|| "watermark must be a boolean".to_string())?;
        parameters.insert("watermark".into(), json!(watermark));
    }
    if let Some(negative_prompt) = optional_string(raw, "negative_prompt")? {
        if model != "qwen-image-3.0-pro" {
            return Err("negative_prompt is supported only by qwen-image-3.0-pro".to_string());
        }
        parameters.insert("negative_prompt".into(), json!(negative_prompt));
    }
    if let Some(prompt_extend) = raw.get("prompt_extend") {
        let prompt_extend = prompt_extend
            .as_bool()
            .ok_or_else(|| "prompt_extend must be a boolean".to_string())?;
        if model != "qwen-image-3.0-pro" {
            return Err("prompt_extend is not supported by this image model".to_string());
        }
        parameters.insert("prompt_extend".into(), json!(prompt_extend));
    }
    let payload = json!({
        "model":model,
        "input":{"messages":[{"role":"user","content":[{"text":prompt}]}]},
        "parameters":parameters
    });
    Ok((model, payload, response_format.to_string()))
}

fn build_video_payload(raw: &Value) -> Result<(String, Value, Option<i64>), String> {
    let model = selected_model(raw, VIDEO_PATH)?;
    let prompt = raw
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| "video prompt is required".to_string())?;
    if prompt.chars().count() > 10_000 {
        return Err("video prompt must not exceed 10000 characters".to_string());
    }
    if [
        "input",
        "content",
        "input_reference",
        "image",
        "images",
        "media",
        "audio",
        "reference_image",
    ]
    .iter()
    .any(|field| raw.get(field).is_some())
    {
        return Err(
            "wan3.0-video text-to-video requests use prompt without input media".to_string(),
        );
    }
    let mut parameters = serde_json::Map::new();
    let mut ratio = optional_string(raw, "ratio")?.map(str::to_owned);
    let mut resolution = optional_string(raw, "resolution")?.map(str::to_owned);
    if let Some(size) = optional_string(raw, "size")? {
        if let Some(value) = size.to_ascii_uppercase().strip_suffix('P') {
            if !matches!(value, "480" | "720" | "1080") {
                return Err("size must be 480P, 720P, 1080P, or widthxheight".to_string());
            }
            if resolution.is_some() {
                return Err("specify either size or resolution, not both".to_string());
            }
            resolution = Some(size.to_ascii_uppercase());
        } else {
            let (detected_ratio, detected_resolution) = video_size(size)?;
            if ratio.is_some_and(|existing| existing != detected_ratio) {
                return Err("size and ratio specify different aspect ratios".to_string());
            }
            ratio = Some(detected_ratio);
            if resolution.is_none() {
                resolution = Some(detected_resolution);
            }
        }
    }
    if let Some(resolution) = resolution {
        let resolution = resolution.to_ascii_uppercase();
        if !matches!(resolution.as_str(), "480P" | "720P" | "1080P") {
            return Err("resolution must be 480P, 720P, or 1080P".to_string());
        }
        parameters.insert("resolution".into(), json!(resolution));
    }
    if let Some(ratio) = ratio {
        if !matches!(
            ratio.as_str(),
            "adaptive" | "21:9" | "16:9" | "4:3" | "1:1" | "3:4" | "9:16"
        ) {
            return Err("ratio must be adaptive, 21:9, 16:9, 4:3, 1:1, 3:4, or 9:16".to_string());
        }
        parameters.insert("ratio".into(), json!(ratio));
    }
    let duration = match (raw.get("duration"), raw.get("seconds")) {
        (Some(_), Some(_)) => return Err("specify duration or seconds, not both".to_string()),
        (Some(value), None) => Some(parse_duration(value)?),
        (None, Some(value)) => Some(parse_duration(value)?),
        (None, None) => None,
    };
    if let Some(duration) = duration {
        parameters.insert("duration".into(), json!(duration));
    }
    for field in ["prompt_extend", "watermark"] {
        if let Some(value) = raw.get(field) {
            let value = value
                .as_bool()
                .ok_or_else(|| format!("{field} must be a boolean"))?;
            parameters.insert(field.into(), json!(value));
        }
    }
    let payload = json!({"model":model,"input":{"prompt":prompt},"parameters":parameters});
    Ok((model, payload, duration.filter(|value| *value > 0)))
}

fn selected_model(raw: &Value, endpoint: &str) -> Result<String, String> {
    let model = raw
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "model is required".to_string())?;
    let (target, model) = crate::source::v1::provider::explicit_provider_model(model)
        .ok_or_else(|| "Qwen media requests require an explicit cmp: model prefix".to_string())?;
    if target != crate::source::TargetModel::Compatible {
        return Err("Qwen media requests require a cmp: model prefix".to_string());
    }
    if !accounts::supports_qwen_media_endpoint(&model, endpoint) {
        return Err("the selected model does not support this Qwen media endpoint".to_string());
    }
    Ok(model)
}

fn normalize_image_size(model: &str, size: &str) -> Result<String, String> {
    let size = size.trim();
    if matches!(size, "1K" | "2K" | "4K") {
        if size == "4K" && model != "wan2.7-image-pro" {
            return Err("4K image output is supported only by wan2.7-image-pro".to_string());
        }
        if size == "2K" && model == "qwen-image-3.0-pro" {
            return Err("qwen-image-3.0-pro uses explicit width*height image sizes".to_string());
        }
        return Ok(size.to_string());
    }
    let (width, height) = size
        .split_once('x')
        .or_else(|| size.split_once('*'))
        .ok_or_else(|| "size must be widthxheight, width*height, 1K, 2K, or 4K".to_string())?;
    let width = width
        .parse::<u32>()
        .map_err(|_| "size dimensions must be positive integers".to_string())?;
    let height = height
        .parse::<u32>()
        .map_err(|_| "size dimensions must be positive integers".to_string())?;
    if width == 0 || height == 0 {
        return Err("size dimensions must be positive integers".to_string());
    }
    let min = if model == "qwen-image-3.0-pro" {
        512
    } else {
        768
    };
    let max = if model == "wan2.7-image-pro" {
        4096
    } else {
        2048
    };
    let short = width.min(height);
    let long = width.max(height);
    if short < min || long > max || long > short.saturating_mul(8) {
        return Err(format!("size dimensions for {model} must be between {min} and {max} with an aspect ratio from 1:8 to 8:1"));
    }
    Ok(format!("{width}*{height}"))
}

fn video_size(size: &str) -> Result<(String, String), String> {
    let (width, height) = size
        .split_once('x')
        .ok_or_else(|| "size must be 480P, 720P, 1080P, or widthxheight".to_string())?;
    let width = width
        .parse::<u32>()
        .map_err(|_| "size dimensions must be positive integers".to_string())?;
    let height = height
        .parse::<u32>()
        .map_err(|_| "size dimensions must be positive integers".to_string())?;
    if width == 0 || height == 0 {
        return Err("size dimensions must be positive integers".to_string());
    }
    let gcd = greatest_common_divisor(width, height);
    let ratio = format!("{}:{}", width / gcd, height / gcd);
    let ratio = match ratio.as_str() {
        "21:9" | "7:3" => "21:9",
        "16:9" => "16:9",
        "4:3" => "4:3",
        "1:1" => "1:1",
        "3:4" => "3:4",
        "9:16" => "9:16",
        _ => {
            return Err("size aspect ratio must be 21:9, 16:9, 4:3, 1:1, 3:4, or 9:16".to_string())
        }
    };
    let max = width.max(height);
    let resolution = if max <= 854 {
        "480P"
    } else if max <= 1280 {
        "720P"
    } else {
        "1080P"
    };
    Ok((ratio.to_string(), resolution.to_string()))
}

fn greatest_common_divisor(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn parse_duration(value: &Value) -> Result<i64, String> {
    let duration = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        .ok_or_else(|| "duration must be an integer".to_string())?;
    if duration != -1 && !(2..=30).contains(&duration) {
        return Err(
            "duration must be between 2 and 30 seconds, or -1 for automatic duration".to_string(),
        );
    }
    Ok(duration)
}

fn optional_string<'a>(value: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(format!("{field} must be a string")),
    }
}

fn image_urls(value: &Value) -> Result<Vec<String>, &'static str> {
    let mut urls = Vec::new();
    let choices = value
        .pointer("/output/choices")
        .and_then(Value::as_array)
        .ok_or("Qwen image response did not contain generated images")?;
    for choice in choices {
        let Some(parts) = choice.pointer("/message/content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            if let Some(image) = part
                .get("image")
                .and_then(Value::as_str)
                .filter(|image| !image.is_empty())
            {
                urls.push(image.to_string());
            }
        }
    }
    if urls.is_empty() {
        Err("Qwen image response did not contain generated images")
    } else {
        Ok(urls)
    }
}

fn provider_error_envelope(value: &Value) -> bool {
    value
        .get("code")
        .is_some_and(|code| !code.is_null() && code.as_str() != Some(""))
        && value.get("message").is_some()
        && value.get("output").is_none()
}

fn qwen_account_provider_name(service: Service) -> &'static str {
    match service {
        Service::QwenTokenPlan => "qwen_token_plan",
        Service::QwenModelStudio => "qwen_model_studio",
        _ => "qwen",
    }
}

fn translate_video_status(
    value: &Value,
    task_id: &str,
    model: &str,
    created_at: Option<i64>,
    duration: Option<i64>,
    service: Service,
) -> Result<Value, &'static str> {
    let output = value.get("output").unwrap_or(value);
    let provider_status = output
        .get("task_status")
        .or_else(|| output.get("status"))
        .and_then(Value::as_str)
        .ok_or("Qwen video status response did not include a task status")?;
    let normalized = provider_status.to_ascii_uppercase();
    let status = match normalized.as_str() {
        "PENDING" | "QUEUED" | "SUBMITTED" => "queued",
        "RUNNING" | "PROCESSING" => "in_progress",
        "SUCCEEDED" | "SUCCESS" | "COMPLETED" => "completed",
        "FAILED" | "FAILURE" => "failed",
        "CANCELED" | "CANCELLED" => "cancelled",
        _ => return Err("Qwen returned an unknown video task status"),
    };
    let url = if status == "completed" {
        Some(
            output
                .get("video_url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
                .ok_or("Qwen completed video response did not include a video URL")?,
        )
    } else {
        None
    };
    let now = chrono::Utc::now().timestamp();
    Ok(json!({
        "id":task_id,
        "object":"video",
        "model":model,
        "status":status,
        "provider_status":provider_status,
        "provider":qwen_account_provider_name(service),
        "task_id":task_id,
        "created_at":created_at.unwrap_or(now),
        "completed_at":if matches!(status,"completed"|"failed"|"cancelled") { Some(now) } else { None },
        "progress":if status == "completed" { 100 } else { output.get("progress").and_then(Value::as_u64).unwrap_or(0).min(99) },
        "seconds":duration,
        "url":url,
        "error":if status == "failed" { Some(json!({"message":"Video generation failed"})) } else { None }
    }))
}

fn remember_video_task(
    state: &crate::AppState,
    task_id: &str,
    account: &CompatibleAccount,
    model: &str,
    duration: Option<i64>,
) {
    let now = chrono::Utc::now().timestamp();
    let mut tasks = state.compatible_video_tasks.lock().unwrap();
    tasks.retain(|_, binding| now.saturating_sub(binding.created_at) <= VIDEO_TASK_BINDING_TTL);
    tasks.insert(
        task_id.to_string(),
        VideoTaskBinding {
            account_key: crate::compatible_stats_key(account),
            model: model.to_string(),
            created_at: now,
            duration,
        },
    );
}

fn accounts_for_video_task(
    state: &crate::AppState,
    binding: Option<&VideoTaskBinding>,
) -> Vec<(CompatibleAccount, bool)> {
    let accounts = accounts::candidate_qwen_media_accounts(state, "wan3.0-video");
    match binding {
        Some(binding) => {
            let selected = accounts
                .iter()
                .position(|account| crate::compatible_stats_key(account) == binding.account_key);
            if selected != Some(0) {
                if let Some(first) = accounts.first() {
                    crate::router_reservation_cancelled(
                        state,
                        "compatible",
                        &crate::compatible_stats_key(first),
                    );
                }
            }
            selected
                .map(|index| vec![(accounts[index].clone(), index == 0)])
                .unwrap_or_default()
        }
        None => accounts
            .into_iter()
            .enumerate()
            .map(|(index, account)| (account, index == 0))
            .collect(),
    }
}

fn media_accounts(state: &crate::AppState, model: &str, endpoint: &str) -> Vec<CompatibleAccount> {
    accounts::candidate_qwen_media_accounts(state, model)
        .into_iter()
        .filter(|account| accounts::supports_media_endpoint(account.service, model, endpoint))
        .collect()
}

fn qwen_endpoint(account: &CompatibleAccount, resource: &str) -> Result<String, &'static str> {
    let base = account
        .qwen_media_origin()
        .ok_or("Qwen media account URL is invalid")?;
    Ok(format!("{base}/api/v1/services/{resource}"))
}

fn is_safe_task_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn error(state: &crate::AppState, status: StatusCode, message: impl Into<String>) -> Response {
    crate::source_error_response(
        state.request_source_api,
        status,
        message.into(),
        "api_error",
        None,
        "api_error",
    )
}

fn safe_upstream_message(operation: &str, status: StatusCode) -> String {
    format!("Qwen {operation} request failed with HTTP {status}")
}

fn record_usage_or_unknown(
    state: &crate::AppState,
    context: &crate::UsageContext,
    usage: Option<&Value>,
) {
    if let Some(usage) = usage.filter(|usage| {
        usage.get("input_tokens").and_then(Value::as_u64).is_some()
            || usage.get("output_tokens").and_then(Value::as_u64).is_some()
    }) {
        let metrics = crate::usage_metrics_from_response_value(&json!({"usage":usage}));
        crate::record_usage_success(state, context, &metrics);
    } else if let Some(usage) = usage {
        crate::record_request_completed_with_unknown_usage_and_raw_usage(
            state,
            context,
            Some(usage.clone()),
        );
    } else {
        crate::record_request_completed_with_unknown_usage(state, context);
    }
}

struct UsageGuard {
    state: crate::AppState,
    context: crate::UsageContext,
    settled: bool,
}

impl UsageGuard {
    fn new(state: crate::AppState, context: crate::UsageContext) -> Self {
        Self {
            state,
            context,
            settled: false,
        }
    }

    fn succeed(&mut self, usage: Option<&Value>) {
        if !self.settled {
            record_usage_or_unknown(&self.state, &self.context, usage);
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
            crate::record_request_error_with_health(
                &self.state,
                &self.context,
                "Qwen media request was cancelled before completion",
                false,
            );
            self.settled = true;
        }
    }
}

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

fn safe_image_url(value: &str) -> Result<String, &'static str> {
    let url = reqwest::Url::parse(value).map_err(|_| "Qwen returned an invalid image URL")?;
    if url.scheme() != "https"
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port().is_some_and(|port| port != 443)
        || url.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host.ends_with(".localhost")
                || host
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| !is_public_unicast_ip(ip))
        })
    {
        return Err("Qwen returned an unsafe image URL");
    }
    Ok(url.to_string())
}

async fn image_as_base64(value: &str) -> Result<String, &'static str> {
    if let Some((metadata, data)) = value.split_once(',') {
        if metadata.starts_with("data:image/") && metadata.ends_with(";base64") {
            let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
                .map_err(|_| "Qwen returned invalid base64 image data")?;
            if decoded.len() > MAX_IMAGE_BYTES {
                return Err("Qwen image exceeded the download size limit");
            }
            return Ok(data.to_string());
        }
    }
    let url = safe_image_url(value)?;
    let mut url = reqwest::Url::parse(&url).map_err(|_| "Qwen returned an invalid image URL")?;
    const MAX_REDIRECTS: usize = 3;
    for redirects in 0..=MAX_REDIRECTS {
        let host = url.host_str().ok_or("Qwen returned an invalid image URL")?;
        let port = url
            .port_or_known_default()
            .ok_or("Qwen returned an invalid image URL")?;
        let addresses = match host.parse::<IpAddr>() {
            Ok(address) => vec![SocketAddr::new(address, port)],
            Err(_) => tokio::net::lookup_host((host, port))
                .await
                .map_err(|_| "Qwen image download failed")?
                .collect::<Vec<_>>(),
        };
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|address| !is_public_unicast_ip(address.ip()))
        {
            return Err("Qwen returned an unsafe image URL");
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .no_proxy()
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|_| "Qwen image download failed")?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| "Qwen image download failed")?;
        if response.status().is_redirection() {
            if redirects == MAX_REDIRECTS {
                return Err("Qwen image download exceeded redirect limit");
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or("Qwen image download redirect was invalid")?;
            url = url
                .join(location)
                .map_err(|_| "Qwen image download redirect was invalid")?;
            safe_image_url(url.as_str())?;
            continue;
        }
        if !response.status().is_success() {
            return Err("Qwen image download failed");
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !content_type.to_ascii_lowercase().starts_with("image/") {
            return Err("Qwen image download returned a non-image response");
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_IMAGE_BYTES as u64)
        {
            return Err("Qwen image exceeded the download size limit");
        }
        let mut stream = response.bytes_stream();
        let mut image = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "Qwen image download failed")?;
            if image.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
                return Err("Qwen image exceeded the download size limit");
            }
            image.extend_from_slice(&chunk);
        }
        return Ok(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            image,
        ));
    }
    Err("Qwen image download exceeded redirect limit")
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
            segments[0] & 0xe000 == 0x2000
                && !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_multicast()
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && !(segments[0] == 0x2001 && segments[1] <= 0x01ff)
                && segments[0] != 0x2002
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_013_image_payload_maps_openai_fields_to_qwen_model_studio_shape() {
        let (model, payload, format) = build_image_payload(&json!({
            "model":"cmp:qwen-image-3.0-pro",
            "prompt":"A glass greenhouse at dawn",
            "size":"1024x768",
            "n":2,
            "seed":7,
            "watermark":false,
            "negative_prompt":"blurry",
            "prompt_extend":true,
            "response_format":"b64_json"
        }))
        .unwrap();
        assert_eq!(model, "qwen-image-3.0-pro");
        assert_eq!(
            payload["input"]["messages"][0]["content"][0]["text"],
            "A glass greenhouse at dawn"
        );
        assert_eq!(payload["parameters"]["size"], "1024*768");
        assert_eq!(payload["parameters"]["n"], 2);
        assert_eq!(payload["parameters"]["negative_prompt"], "blurry");
        assert_eq!(payload["parameters"]["seed"], 7);
        assert_eq!(format, "b64_json");
    }

    #[test]
    fn ac_023_token_plan_image_and_video_routes_use_provider_media_origin() {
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
            qwen_endpoint(&account, IMAGE_RESOURCE).unwrap(),
            "https://token-plan.maas.qwencloudapi.com/api/v1/services/aigc/multimodal-generation/generation"
        );
        assert_eq!(
            qwen_endpoint(&account, VIDEO_RESOURCE).unwrap(),
            "https://token-plan.maas.qwencloudapi.com/api/v1/services/aigc/video-generation/video-synthesis"
        );
    }

    #[test]
    fn ac_013_image_payload_rejects_unsupported_model_parameters() {
        for request in [
            json!({"model":"cmp:wan2.7-image","prompt":"a tree","negative_prompt":"text"}),
            json!({"model":"cmp:wan2.7-image-pro","prompt":"a tree","prompt_extend":true}),
            json!({"model":"cmp:qwen3.8-max","prompt":"a tree"}),
            json!({"model":"qwen-image-3.0-pro","prompt":"a tree"}),
        ] {
            assert!(build_image_payload(&request).is_err(), "{request}");
        }
        let error = build_image_payload(&json!({
            "model":"cmp:qwen-image-3.0-pro",
            "prompt":"a tree",
            "input_image":"https://example.test/source.png"
        }))
        .unwrap_err();
        assert!(error.contains("text prompts only"));
    }

    #[test]
    fn ac_013_video_payload_maps_openai_size_and_duration_to_wan_parameters() {
        let (model, payload, duration) = build_video_payload(&json!({
            "model":"cmp:wan3.0-video",
            "prompt":"A sailboat crosses a quiet lake",
            "size":"1280x720",
            "seconds":"12",
            "watermark":false
        }))
        .unwrap();
        assert_eq!(model, "wan3.0-video");
        assert_eq!(
            payload["input"]["prompt"],
            "A sailboat crosses a quiet lake"
        );
        assert_eq!(payload["parameters"]["ratio"], "16:9");
        assert_eq!(payload["parameters"]["resolution"], "720P");
        assert_eq!(payload["parameters"]["duration"], 12);
        assert_eq!(duration, Some(12));
    }

    #[test]
    fn ac_013_video_payload_rejects_invalid_duration_and_unsupported_models() {
        assert!(build_video_payload(
            &json!({"model":"cmp:wan3.0-video","prompt":"x","duration":31})
        )
        .is_err());
        assert!(build_video_payload(
            &json!({"model":"cmp:wan3.0-video","prompt":"x","duration":1})
        )
        .is_err());
        assert!(build_video_payload(&json!({"model":"cmp:qwen3.8-max","prompt":"x"})).is_err());
        let error = build_video_payload(&json!({
            "model":"cmp:wan3.0-video",
            "prompt":"x",
            "input_reference":"https://example.test/source.png"
        }))
        .unwrap_err();
        assert!(error.contains("without input media"));
    }

    #[test]
    fn ac_013_video_status_translates_provider_states_without_leaking_failure_details() {
        let pending = translate_video_status(
            &json!({"output":{"task_status":"RUNNING"}}),
            "task_1",
            "wan3.0-video",
            Some(10),
            Some(8),
            Service::QwenModelStudio,
        )
        .unwrap();
        assert_eq!(pending["status"], "in_progress");
        assert_eq!(pending["seconds"], 8);
        let complete = translate_video_status(
            &json!({"output":{"task_status":"SUCCEEDED","video_url":"https://cdn.example/video.mp4"}}),
            "task_1",
            "wan3.0-video",
            Some(10),
            Some(8),
            Service::QwenModelStudio,
        )
        .unwrap();
        assert_eq!(complete["status"], "completed");
        assert_eq!(complete["provider"], "qwen_model_studio");
        assert_eq!(complete["url"], "https://cdn.example/video.mp4");
        let token_plan = translate_video_status(
            &json!({"output":{"task_status":"RUNNING"}}),
            "task_1",
            "wan3.0-video",
            None,
            None,
            Service::QwenTokenPlan,
        )
        .unwrap();
        assert_eq!(token_plan["provider"], "qwen_token_plan");
        let failed = translate_video_status(
            &json!({"output":{"task_status":"FAILED","message":"private key and provider internals"}}),
            "task_1",
            "wan3.0-video",
            None,
            None,
            Service::QwenModelStudio,
        )
        .unwrap();
        assert_eq!(failed["error"]["message"], "Video generation failed");
        assert!(failed.to_string().contains("private key") == false);
    }

    #[test]
    fn ac_013_video_task_ids_and_image_urls_are_validated() {
        assert!(is_safe_task_id("task_01.ab-cd"));
        assert!(!is_safe_task_id("../task"));
        assert!(!is_safe_task_id("task/other"));
        assert!(safe_image_url("https://cdn.example/image.png").is_ok());
        assert!(safe_image_url("http://127.0.0.1/image.png").is_err());
        assert!(safe_image_url("https://127.0.0.1/image.png").is_err());
    }
}
