use axum::http::{HeaderMap, Method, Uri};
use bytes::Bytes;

use crate::source::{ResponseMode, RouteError, RoutedRequest, TargetModel};

pub mod codex;
pub mod response;
pub mod route;

pub fn route_to_target(
    path: &str,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<RoutedRequest, RouteError> {
    let upstream_path = route::resolve(path, method)?;
    if (*method == Method::GET || *method == Method::HEAD)
        && (upstream_path == "models" || upstream_path == "v1/models")
    {
        return Ok(crate::source::v1::provider::convert(
            crate::source::TargetModel::UnifiedV1Models,
            "models".to_string(),
            uri,
            body,
        ));
    }

    if is_messages_path(&upstream_path) && *method == Method::POST {
        let target = claude_messages_target(&body)?;
        match target {
            TargetModel::MiniMax
            | TargetModel::Copilot
            | TargetModel::Claude
            | TargetModel::Glm
            | TargetModel::Compatible => {
                return Ok(RoutedRequest {
                    target,
                    upstream_path: "anthropic/v1/messages".to_string(),
                    upstream_query: uri.query().map(|value| value.to_string()),
                    upstream_body: crate::source::v1::provider::strip_provider_prefix_from_body(
                        body,
                    ),
                    response_mode: ResponseMode::Passthrough,
                });
            }
            TargetModel::Codex => {
                // Bridge Claude Messages payloads to Codex Responses and
                // translate the result back to Anthropic JSON or SSE.
                return codex::convert_messages(uri, headers, body);
            }
            _ => unreachable!("claude_messages_target rejects unsupported targets"),
        }
    }

    if upstream_path == "responses" && *method == Method::POST {
        // The Responses surface has the same provider adapters and model
        // prefix rules as /v1/responses. Normalize its public path before
        // using the shared route so a target prefix cannot fall through to
        // Codex here.
        return crate::source::v1::route_to_target("/v1/responses", uri, method, headers, body);
    }

    Ok(codex::convert_passthrough(
        upstream_path,
        uri,
        method,
        headers,
        body,
    ))
}

fn claude_messages_target(body: &Bytes) -> Result<TargetModel, RouteError> {
    crate::source::v1::provider::validate_provider_prefix_in_body(body)?;
    let target =
        crate::source::v1::provider::target_from_request_body(body).unwrap_or(TargetModel::Codex);

    if matches!(
        target,
        TargetModel::Antigravity
            | TargetModel::Gemini
            | TargetModel::Qwen
            | TargetModel::DeepSeek
            | TargetModel::Grok
            | TargetModel::Custom
    ) {
        return Err(RouteError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "provider or custom alias is not supported on the Claude Messages endpoint",
        });
    }

    if target == TargetModel::Codex
        && crate::source::v1::provider::has_claude_model_for_codex_prefix(body)
    {
        return Err(RouteError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "Claude model IDs cannot be sent to Codex unchanged; configure an apis.claude model-name override to a Codex-compatible model",
        });
    }

    Ok(target)
}

fn is_messages_path(path: &str) -> bool {
    path == "messages" || path == "v1/messages"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_v1_messages_routes_minimax_to_anthropic_pass_through() {
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/messages",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"MiniMax-M3[1m]","messages":[]}"#),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::MiniMax);
        assert_eq!(routed.upstream_path, "anthropic/v1/messages");
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "MiniMax-M3[1m]");
    }

    #[test]
    fn claude_v1_messages_routes_copilot_to_anthropic_bridge() {
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/messages",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"cop:claude-sonnet-4.5","messages":[]}"#),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::Copilot);
        assert_eq!(routed.upstream_path, "anthropic/v1/messages");
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "claude-sonnet-4.5");
    }

    #[test]
    fn claude_v1_messages_routes_glm_to_anthropic_pass_through() {
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/messages",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"glm:glm-5.2","messages":[]}"#),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::Glm);
        assert_eq!(routed.upstream_path, "anthropic/v1/messages");
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "glm-5.2");
    }

    #[test]
    fn claude_responses_custom_alias_uses_openai_buffering_mode() {
        let uri: Uri = "/claude/responses".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let routed = route_to_target(
            "/claude/responses",
            &uri,
            &Method::POST,
            &headers,
            Bytes::from_static(br#"{"model":"ctm:workhorse","input":"hi"}"#),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::Custom);
        assert_eq!(routed.upstream_path, "responses");
        assert_eq!(routed.response_mode, ResponseMode::SseToJson);
    }

    #[test]
    fn ac_003_rejects_custom_alias_on_claude_messages_before_dispatch() {
        let uri: Uri = "/claude/messages".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let error = route_to_target(
            "/claude/messages",
            &uri,
            &Method::POST,
            &headers,
            Bytes::from_static(br#"{"model":"ctm:workhorse","messages":[{"role":"user","content":"hello"}],"max_tokens":100,"stream":true}"#),
        )
        .unwrap_err();

        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(error.message.contains("custom alias is not supported"));
    }

    #[test]
    fn claude_messages_keeps_non_provider_model_on_codex_bridge() {
        let uri: Uri = "/claude/messages".parse().unwrap();
        let routed = route_to_target(
            "/claude/messages",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(
                br#"{"model":"gpt-5.1","messages":[{"role":"user","content":"hello"}]}"#,
            ),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::Codex);
        assert_eq!(routed.upstream_path, "responses");
    }

    #[test]
    fn ac_002_claude_responses_uses_shared_provider_routing() {
        let uri: Uri = "/claude/responses?store=false".parse().unwrap();
        let routed = route_to_target(
            "/claude/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gem:gemini-2.5-pro","input":"hello"}"#),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::Gemini);
        assert_eq!(routed.upstream_path, "responses");
        assert_eq!(routed.upstream_query.as_deref(), Some("store=false"));
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "gemini-2.5-pro");
    }

    #[test]
    fn ac_003_rejects_unsupported_provider_routes_for_claude_messages() {
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        for model in [
            "agw:gemini-2.5-pro",
            "gem:gemini-2.5-pro",
            "qwn:qwen3.7-plus",
            "dsk:deepseek-v4-pro",
            "grk:grok-4.3",
        ] {
            let body = serde_json::json!({
                "model": model,
                "messages": [{"role":"user","content":"hello"}]
            });
            let error = route_to_target(
                "/claude/v1/messages",
                &uri,
                &Method::POST,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&body).unwrap()),
            )
            .unwrap_err();
            assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST, "{model}");
            assert!(error.message.contains("not supported"), "{model}");
        }
    }

    #[test]
    fn ac_003_rejects_claude_model_ids_routed_to_codex_unchanged() {
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        let error = route_to_target(
            "/claude/v1/messages",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(
                br#"{"model":"cod:claude-sonnet-5","messages":[{"role":"user","content":"hello"}]}"#,
            ),
        )
        .unwrap_err();

        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(error.message.contains("model-name override"));
    }

    #[test]
    fn ac_004_rejects_invalid_provider_prefixes_on_claude_endpoints() {
        for (path, body) in [
            (
                "/claude/v1/messages",
                br#"{"model":"unknown:claude-sonnet-5","messages":[{"role":"user","content":"hello"}]}"#.as_slice(),
            ),
            (
                "/claude/responses",
                br#"{"model":"unknown:gpt-5.1","input":"hello"}"#.as_slice(),
            ),
        ] {
            let uri: Uri = path.parse().unwrap();
            let error = route_to_target(
                path,
                &uri,
                &Method::POST,
                &HeaderMap::new(),
                Bytes::copy_from_slice(body),
            )
            .unwrap_err();
            assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST, "{path}");
            assert!(error.message.contains("invalid provider prefix"), "{path}");
        }
    }

    #[test]
    fn claude_v1_messages_routes_native_claude_to_anthropic_oauth() {
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/messages",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"cld:claude-sonnet-4-20250514","messages":[]}"#),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::Claude);
        assert_eq!(routed.upstream_path, "anthropic/v1/messages");
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "claude-sonnet-4-20250514");
    }

    #[test]
    fn claude_models_routes_to_unified_catalog() {
        let uri: Uri = "/claude/models".parse().unwrap();
        let routed = route_to_target(
            "/claude/models",
            &uri,
            &Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::UnifiedV1Models);
        assert_eq!(routed.upstream_path, "models");
    }

    #[test]
    fn claude_v1_models_routes_to_unified_catalog() {
        let uri: Uri = "/claude/v1/models".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/models",
            &uri,
            &Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::UnifiedV1Models);
        assert_eq!(routed.upstream_path, "models");
    }

    #[test]
    fn claude_v1_models_supports_head_method() {
        let uri: Uri = "/claude/v1/models".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/models",
            &uri,
            &Method::HEAD,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::UnifiedV1Models);
        assert_eq!(routed.upstream_path, "models");
    }

    #[test]
    fn claude_v1_models_preserves_query_string() {
        let uri: Uri = "/claude/v1/models?cursor=abc&limit=50".parse().unwrap();
        let routed = route_to_target(
            "/claude/v1/models",
            &uri,
            &Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();

        assert_eq!(routed.target, TargetModel::UnifiedV1Models);
        assert_eq!(routed.upstream_path, "models");
        assert_eq!(
            routed.upstream_query.as_deref(),
            Some("cursor=abc&limit=50")
        );
    }
}

/// Lists models through the Claude-prefixed compatibility surface.
#[utoipa::path(
    get,
    path = "/claude/models",
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "Raw model list",
            body = crate::source::openapi::UpstreamModelListResponse
        ),
        (
            status = 401,
            description = "Missing or invalid proxy API key",
            body = String
        )
    )
)]
#[allow(dead_code)]
pub(crate) fn models_doc() {}

/// Lists models through the Claude-prefixed, versioned compatibility surface.
#[utoipa::path(
    get,
    path = "/claude/v1/models",
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "Raw model list",
            body = crate::source::openapi::UpstreamModelListResponse
        ),
        (
            status = 401,
            description = "Missing or invalid proxy API key",
            body = String
        )
    )
)]
#[allow(dead_code)]
pub(crate) fn models_v1_doc() {}

/// Accepts a Claude-style messages payload and bridges it to the Codex responses backend.
#[utoipa::path(
    post,
    path = "/claude/messages",
    request_body(
        content = crate::source::openapi::ClaudeMessagesCreateRequest,
        content_type = "application/json",
        description = "Claude-style messages payload"
    ),
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "Bridged response from the Codex backend",
            body = crate::source::openapi::ResponseSummary
        ),
        (
            status = 401,
            description = "Missing or invalid proxy API key",
            body = String
        )
    )
)]
#[allow(dead_code)]
pub(crate) fn messages_doc() {}

/// Sends a Responses payload through the Claude-prefixed surface using shared provider routing.
#[utoipa::path(
    post,
    path = "/claude/responses",
    request_body(
        content = crate::source::openapi::CodexResponsesCreateRequest,
        content_type = "application/json",
        description = "OpenAI Responses API payload"
    ),
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "Responses-compatible result from the provider selected by the model",
            body = crate::source::openapi::ResponseSummary
        ),
        (
            status = 401,
            description = "Missing or invalid proxy API key",
            body = crate::source::openapi::OpenAiErrorResponse
        )
    )
)]
#[allow(dead_code)]
pub(crate) fn responses_doc() {}
