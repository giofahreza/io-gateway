#![allow(dead_code)]

use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi, ToSchema};
use utoipa_swagger_ui::Config;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "IO Gateway API",
        version = "0.1.0",
        description = "OpenAI-compatible gateway APIs. Qwen Token Plan and Model Studio audio, image, and video requests require an explicitly configured Compatible account, exact `cmp:` model IDs, and the matching `endpoint_support` capability in `/v1/models`. ASR, TTS, and realtime behavior is documented in [Qwen Audio](docs/qwen-model-studio-audio.md); image and video behavior is documented in [Qwen Images and Video](docs/qwen-model-studio-media.md). Token Plan media calls use the account's official root-level media host without changing its chat URLs. Managed API-key request quotas apply to media requests; ASR and realtime fail closed when strict input-token policies require unmeasurable audio input. Provider references include Alibaba's [ASR HTTP API](https://help.aliyun.com/en/model-studio/qwen-audio-asr-http-api), [TTS HTTP API](https://help.aliyun.com/en/model-studio/qwen-audio-tts-http-api), [realtime WebSocket API](https://help.aliyun.com/en/model-studio/audio-realtime-websocket-access), [text-to-image guide](https://help.aliyun.com/en/model-studio/text-to-image), [Wan 2.7 text-to-video guide](https://help.aliyun.com/en/model-studio/text-to-video-guide), and [Wan 3.0 video generation guide](https://help.aliyun.com/en/model-studio/wan3-video-generation-guide). Grok and MiniMax also have provider-specific image and video adapters selected by explicit `grk:` or `min:` model prefixes; see xAI's [image generation guide](https://docs.grok.com/developers/model-capabilities/images/generation.md), [video generation guide](https://docs.grok.com/developers/model-capabilities/video/generation.md), and [video REST API reference](https://docs.grok.com/developers/rest-api-reference/inference/videos.md), and MiniMax's [H3 image API](https://platform.minimax.io/docs/api-reference/image-generation-h3-generations.md) and [H3 video API](https://platform.minimax.io/docs/api-reference/video-generation-v2-create.md). Model entries expose endpoint capabilities, including whether video task polling is available. The OpenAI Videos API routes `POST /v1/videos` and `GET /v1/videos/{id}/content` are absent because OpenAI's [official deprecations page](https://developers.openai.com/api/docs/deprecations#past-deprecations) records its September 24, 2026 shutdown and no one-to-one replacement. The gateway's `/v1/videos/generations` and `/v1/videos/{task_id}` routes are separate provider-specific adapters."
    ),
    paths(
        crate::health,
        crate::dashboard_root,
        crate::dashboard,
        crate::dashboard_json,
        crate::quota_json_route,
        crate::login_start_route,
        crate::login_submit_route,
        crate::delete_credential_route,
        crate::toggle_credential_route,
        codex_reset_credit_automation_get_doc,
        codex_reset_credit_automation_post_doc,
        codex_reset_credit_consume_doc,
        swagger_ui_redirect,
        openapi_json,
        crate::source::v1::models_doc,
        crate::source::v1::model_doc,
        crate::source::v1::responses_create_doc,
        crate::source::v1::audio_transcriptions_doc,
        crate::source::v1::audio_speech_doc,
        crate::source::v1::realtime_doc,
        crate::source::v1::image_generations_doc,
        crate::source::v1::video_generations_doc,
        crate::source::v1::video_status_doc,
        crate::source::codex::models_doc,
        crate::source::codex::responses_doc,
        crate::source::claude::models_doc,
        crate::source::claude::models_v1_doc,
        crate::source::claude::messages_doc,
        crate::source::claude::responses_doc
    ),
    components(schemas(
        DashboardJsonResponse,
        DashboardAccount,
        QuotaResponse,
        QuotaAccount,
        QuotaSummaryField,
        QuotaCredits,
        QuotaRateSummary,
        QuotaWindowSummary,
        LoginStartResponse,
        ActionResponse,
        LoginSubmitRequest,
        DeleteCredentialRequest,
        ToggleCredentialRequest,
        OpenAiModelListResponse,
        OpenAiModel,
        ModelEndpointSupport,
        AudioTranscriptionRequest,
        AudioTranscriptionResponse,
        AudioTranscriptionSegment,
        AudioTranscriptionWord,
        AudioTranscriptionUsage,
        AudioSpeechRequest,
        MediaGenerationRequest,
        ImageGenerationResponse,
        GeneratedImage,
        VideoTaskResponse,
        UpstreamModelListResponse,
        UpstreamModel,
        V1ResponsesCreateRequest,
        CodexResponsesCreateRequest,
        CodexInputMessage,
        CodexInputContentPart,
        ToolDescriptor,
        ClaudeMessagesCreateRequest,
        ClaudeMessage,
        ClaudeContentPart,
        ResponseSummary,
        OpenAiErrorResponse,
        OpenAiErrorBody,
        CodexResetCreditAutomationPolicyRequest,
        CodexResetCreditAutomationResponse,
        CodexResetCreditAutomationDefaults,
        CodexResetCreditAutomationAccount,
        CodexResetCreditAutomationPolicy,
        CodexResetCreditAutomationAction,
        CodexResetCreditConsumeRequest
    )),
    modifiers(&SecurityAddon)
)]
pub struct ApiDoc;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi
            .components
            .get_or_insert_with(Default::default)
            .add_security_scheme(
                "bearer_auth",
                SecurityScheme::Http(
                    HttpBuilder::new()
                        .scheme(HttpAuthScheme::Bearer)
                        .bearer_format("API key")
                        .build(),
                ),
            );
    }
}

/// Serves the generated OpenAPI document consumed by Swagger UI.
#[utoipa::path(
    get,
    path = "/api-docs/openapi.json",
    responses((status = 200, description = "OpenAPI JSON", body = String))
)]
pub async fn openapi_json() -> impl IntoResponse {
    Json(ApiDoc::openapi())
}

/// Redirects the Swagger entrypoint to the UI root.
#[utoipa::path(
    get,
    path = "/docs",
    responses((status = 303, description = "Redirects to /docs/"))
)]
pub async fn swagger_ui_redirect() -> impl IntoResponse {
    Redirect::to("/docs/")
}

pub async fn swagger_ui_root() -> impl IntoResponse {
    swagger_ui_file("")
}

pub async fn swagger_ui_asset(Path(rest): Path<String>) -> impl IntoResponse {
    swagger_ui_file(&rest)
}

fn swagger_ui_file(path: &str) -> Response {
    let config = Arc::new(Config::new(["/api-docs/openapi.json"]).try_it_out_enabled(true));
    match utoipa_swagger_ui::serve(path, config) {
        Ok(Some(file)) => (
            StatusCode::OK,
            [("Content-Type", file.content_type)],
            file.bytes.into_owned(),
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

#[derive(Serialize, ToSchema)]
pub(crate) struct DashboardJsonResponse {
    total_requests: u64,
    total_errors: u64,
    accounts: Vec<DashboardAccount>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct DashboardAccount {
    label: String,
    account_id: String,
    requests: u64,
    errors: u64,
    file_name: Option<String>,
    enabled: bool,
    expired_at: Option<String>,
    last_success_at: Option<String>,
    last_error_at: Option<String>,
    last_error_message: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaResponse {
    accounts: Vec<QuotaAccount>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaAccount {
    label: String,
    account_id: String,
    file_name: String,
    plan_type: Option<String>,
    code_generation: Option<QuotaRateSummary>,
    code_review: Option<QuotaRateSummary>,
    credits: Option<QuotaCredits>,
    quota_summary: Option<Vec<QuotaSummaryField>>,
    error: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaSummaryField {
    label: String,
    value: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaCredits {
    has_credits: Option<bool>,
    unlimited: Option<bool>,
    balance: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaRateSummary {
    five_hour: Option<QuotaWindowSummary>,
    weekly: Option<QuotaWindowSummary>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaWindowSummary {
    used_percent: Option<f64>,
    reset_label: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct LoginStartResponse {
    url: String,
    state: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ActionResponse {
    ok: bool,
    message: String,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct LoginSubmitRequest {
    redirect_url: String,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct DeleteCredentialRequest {
    file_name: String,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct ToggleCredentialRequest {
    file_name: String,
    enabled: String,
}

/// Reads the administrator-visible, privacy-safe status of automatic Codex
/// reset-credit redemption. The runtime route requires an administrator
/// session when dashboard authentication is configured.
#[utoipa::path(
    get,
    path = "/admin/codex/reset-credit-automation",
    responses(
        (status = 200, description = "Automation policies and safe action status", body = CodexResetCreditAutomationResponse),
        (status = 401, description = "Administrator login required", body = ActionResponse),
        (status = 503, description = "Durable policy state is unavailable", body = ActionResponse)
    )
)]
#[allow(dead_code)]
pub(crate) fn codex_reset_credit_automation_get_doc() {}

/// Creates, edits, or disables one stable Codex-account automation policy.
#[utoipa::path(
    post,
    path = "/admin/codex/reset-credit-automation",
    request_body(content = CodexResetCreditAutomationPolicyRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "Saved automation policies and safe action status", body = CodexResetCreditAutomationResponse),
        (status = 400, description = "Invalid policy or unavailable enabled account", body = ActionResponse),
        (status = 401, description = "Administrator login required", body = ActionResponse),
        (status = 503, description = "Durable policy state is unavailable", body = ActionResponse)
    )
)]
#[allow(dead_code)]
pub(crate) fn codex_reset_credit_automation_post_doc() {}

/// Manually redeems one concrete Codex reset credit through the same durable
/// action ledger as the automatic worker. The server owns the idempotency key.
#[utoipa::path(
    post,
    path = "/codex/rate-limit-reset-credit/consume",
    request_body(content = CodexResetCreditConsumeRequest, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "Coordinated redemption result", body = ActionResponse),
        (status = 401, description = "Administrator login required", body = ActionResponse)
    )
)]
#[allow(dead_code)]
pub(crate) fn codex_reset_credit_consume_doc() {}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CodexResetCreditAutomationPolicyRequest {
    /// Must be a stable `codex:account_id:<id>` identity.
    account_key: String,
    enabled: bool,
    /// 1–1440; default 30.
    scan_interval_minutes: Option<u64>,
    /// 1–10080; default 60.
    expiry_window_minutes: Option<u64>,
    /// Must be smaller than `expiry_window_minutes`; default 5.
    final_attempt_minutes: Option<u64>,
    /// 0–10080; default 10.
    min_natural_reset_remaining_minutes: Option<u64>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CodexResetCreditAutomationResponse {
    ok: bool,
    defaults: CodexResetCreditAutomationDefaults,
    accounts: Vec<CodexResetCreditAutomationAccount>,
    policies: Vec<CodexResetCreditAutomationPolicy>,
    actions: Vec<CodexResetCreditAutomationAction>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CodexResetCreditAutomationDefaults {
    scan_interval_minutes: u64,
    expiry_window_minutes: u64,
    final_attempt_minutes: u64,
    min_natural_reset_remaining_minutes: u64,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CodexResetCreditAutomationAccount {
    account_key: String,
    label: String,
    account_id: String,
    file_name: Option<String>,
    enabled: bool,
    eligible: bool,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CodexResetCreditAutomationPolicy {
    account_key: String,
    enabled: bool,
    scan_interval_minutes: u64,
    expiry_window_minutes: u64,
    final_attempt_minutes: u64,
    min_natural_reset_remaining_minutes: u64,
    next_scan_at: Option<String>,
    updated_at: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct CodexResetCreditAutomationAction {
    id: String,
    account_key: String,
    credit_id: String,
    reset_type: String,
    credit_expires_at: Option<String>,
    state: String,
    trigger: String,
    next_attempt_at: String,
    attempt_count: u64,
    last_outcome: Option<String>,
    created_at: String,
    updated_at: String,
    submitted_at: Option<String>,
    verified_at: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CodexResetCreditConsumeRequest {
    file_name: Option<String>,
    label: Option<String>,
    account_id: Option<String>,
    /// Required: an opaque credit ID returned by the quota read.
    credit_id: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct OpenAiModelListResponse {
    object: String,
    data: Vec<OpenAiModel>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct OpenAiModel {
    id: String,
    object: String,
    created: i64,
    owned_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint_support: Option<ModelEndpointSupport>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ModelEndpointSupport {
    /// True only when an enabled account and model family support this route.
    #[serde(rename = "audio/transcriptions")]
    audio_transcriptions: bool,
    #[serde(rename = "audio/speech")]
    audio_speech: bool,
    realtime: bool,
    #[serde(rename = "images/generations")]
    image_generation: bool,
    #[serde(rename = "videos/generations")]
    video_generation: bool,
    /// True only when a provider task status adapter exists for this model.
    #[serde(rename = "videos/{task_id}")]
    video_task_status: bool,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct AudioTranscriptionRequest {
    /// Explicit provider-prefixed ASR model, such as `cmp:qwen-audio-3.0-asr-flash`.
    model: String,
    /// Uploaded audio or supported video container.
    #[schema(value_type = String, format = Binary)]
    file: String,
    /// BCP-47 language hint passed to Qwen.
    language: Option<String>,
    /// Optional context to improve recognition of names or domain terms.
    prompt: Option<String>,
    /// One of `json`, `text`, `verbose_json`, `srt`, or `vtt`.
    response_format: Option<String>,
    /// Repeated `segment` and/or `word` values; requires `verbose_json`. Defaults to `segment`.
    #[serde(rename = "timestamp_granularities[]")]
    #[schema(value_type = Vec<String>, example = json!(["segment", "word"]))]
    timestamp_granularities: Option<Vec<String>>,
    /// Stream JSON transcription events from the completed ASR result.
    stream: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct AudioTranscriptionResponse {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segments: Option<Vec<AudioTranscriptionSegment>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<Vec<AudioTranscriptionWord>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<AudioTranscriptionUsage>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct AudioTranscriptionSegment {
    id: u64,
    start: f64,
    end: f64,
    text: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct AudioTranscriptionWord {
    word: String,
    start: f64,
    end: f64,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct AudioTranscriptionUsage {
    #[serde(rename = "type")]
    kind: String,
    seconds: f64,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct AudioSpeechRequest {
    /// Explicit provider-prefixed TTS model, such as `cmp:qwen-audio-3.0-tts-plus`.
    model: String,
    /// Text to synthesize; the gateway accepts 1 to 4096 characters.
    input: String,
    /// Qwen voice name for the selected TTS model.
    voice: String,
    /// One of `mp3`, `opus`, `wav`, or `pcm`.
    response_format: Option<String>,
    /// Playback speed from 0.5 through 2.0.
    speed: Option<f64>,
    /// Request streaming output.
    stream: Option<bool>,
    /// `audio` for audio bytes or `sse` for base64 audio events.
    stream_format: Option<String>,
    language: Option<String>,
    instructions: Option<String>,
}

/// A provider-prefixed media request. Fields beyond `model` and `prompt` are
/// adapter-specific and remain top-level fields in the request body.
#[derive(Deserialize, ToSchema)]
pub(crate) struct MediaGenerationRequest {
    /// Explicit provider-prefixed model, such as `min:MiniMax-H3` or `grk:grok-imagine-video-1.5`.
    model: String,
    /// Prompt text used by adapters that accept a top-level prompt. MiniMax H3 video also accepts `content`.
    prompt: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ImageGenerationResponse {
    created: Option<i64>,
    model: Option<String>,
    provider: Option<String>,
    data: Option<Vec<GeneratedImage>>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct GeneratedImage {
    url: Option<String>,
    b64_json: Option<String>,
    revised_prompt: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct VideoTaskResponse {
    id: Option<String>,
    task_id: Option<String>,
    object: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    /// Gateway state: queued, in_progress, completed, failed, or cancelled.
    status: String,
    provider_status: Option<String>,
    status_url: Option<String>,
    url: Option<String>,
    error: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct UpstreamModelListResponse {
    models: Vec<UpstreamModel>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct UpstreamModel {
    id: Option<String>,
    slug: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct V1ResponsesCreateRequest {
    model: String,
    input: String,
    instructions: Option<String>,
    stream: Option<bool>,
    tools: Option<Vec<ToolDescriptor>>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CodexResponsesCreateRequest {
    model: String,
    input: Vec<CodexInputMessage>,
    instructions: Option<String>,
    stream: Option<bool>,
    tools: Option<Vec<ToolDescriptor>>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CodexInputMessage {
    role: String,
    content: Vec<CodexInputContentPart>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CodexInputContentPart {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct ToolDescriptor {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct ClaudeMessagesCreateRequest {
    model: String,
    messages: Vec<ClaudeMessage>,
    system: Option<String>,
    stream: Option<bool>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct ClaudeMessage {
    role: String,
    content: Vec<ClaudeContentPart>,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct ClaudeContentPart {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ResponseSummary {
    id: Option<String>,
    object: String,
    model: Option<String>,
    status: Option<String>,
    output_text: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct OpenAiErrorResponse {
    error: OpenAiErrorBody,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct OpenAiErrorBody {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_009_openapi_documents_audio_realtime_and_model_capability_contracts() {
        let document = ApiDoc::openapi();
        let description = document.info.description.as_deref().unwrap_or_default();
        for expected in [
            "endpoint_support",
            "request quotas",
            "qwen-audio-asr-http-api",
            "qwen-audio-tts-http-api",
            "audio-realtime-websocket-access",
            "docs.grok.com/developers/model-capabilities/images/generation.md",
            "docs.grok.com/developers/model-capabilities/video/generation.md",
            "docs.grok.com/developers/rest-api-reference/inference/videos.md",
            "platform.minimax.io/docs/api-reference/image-generation-h3-generations.md",
            "platform.minimax.io/docs/api-reference/video-generation-v2-create.md",
            "2026",
            "/v1/videos/{id}/content",
        ] {
            assert!(description.contains(expected), "missing {expected}");
        }
        for path in [
            "/v1/audio/transcriptions",
            "/v1/audio/speech",
            "/v1/realtime",
            "/v1/images/generations",
            "/v1/videos/generations",
            "/v1/videos/{task_id}",
        ] {
            assert!(document.paths.paths.contains_key(path), "missing {path}");
        }
        let schemas = &document.components.as_ref().unwrap().schemas;
        for schema in [
            "AudioTranscriptionRequest",
            "AudioTranscriptionResponse",
            "AudioTranscriptionWord",
            "AudioTranscriptionUsage",
            "AudioSpeechRequest",
            "MediaGenerationRequest",
            "ImageGenerationResponse",
            "VideoTaskResponse",
            "ModelEndpointSupport",
        ] {
            assert!(schemas.contains_key(schema), "missing {schema} schema");
        }
        let transcription_request =
            serde_json::to_value(&schemas["AudioTranscriptionRequest"]).unwrap();
        assert!(transcription_request["properties"]["timestamp_granularities[]"].is_object());
        let transcription_response =
            serde_json::to_value(&schemas["AudioTranscriptionResponse"]).unwrap();
        assert!(transcription_response["properties"]["words"].is_object());
        assert!(transcription_response["properties"]["usage"].is_object());
        let word_schema = serde_json::to_value(&schemas["AudioTranscriptionWord"]).unwrap();
        assert!(word_schema["properties"]["word"].is_object());
        assert!(word_schema["properties"]["start"].is_object());
        assert!(word_schema["properties"]["end"].is_object());
        let usage_schema = serde_json::to_value(&schemas["AudioTranscriptionUsage"]).unwrap();
        assert!(usage_schema["properties"]["type"].is_object());
        assert!(usage_schema["properties"]["seconds"].is_object());
        let serialized = serde_json::to_string(&document).unwrap();
        assert!(serialized.contains("16 MiB including multipart framing"));
        assert!(serialized.contains("timestamp_granularities[]"));
        assert!(serialized.contains("AudioTranscriptionWord"));
        assert!(serialized.contains("AudioTranscriptionUsage"));
        assert!(serialized.contains("videos/{task_id}"));
        assert!(serialized.contains("MiniMax H3 V2"));
    }
}
