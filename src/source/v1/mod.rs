use axum::http::{HeaderMap, Method, Uri};
use bytes::Bytes;

use crate::source::{RouteError, RoutedRequest};

pub mod chat_bridge;
pub mod codex;
pub mod multimodal;
pub mod provider;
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
        && (upstream_path == "models" || upstream_path.starts_with("models/"))
    {
        return Ok(provider::convert(
            crate::source::TargetModel::UnifiedV1Models,
            upstream_path,
            uri,
            body,
        ));
    }

    if *method == Method::GET && upstream_path.starts_with("videos/") {
        return Ok(provider::convert(
            crate::source::TargetModel::MiniMax,
            upstream_path,
            uri,
            body,
        ));
    }

    if matches!(upstream_path.as_str(), "responses" | "responses/compact")
        && *method == Method::POST
    {
        let body = crate::source::decode_stringified_responses_input(body);
        provider::validate_provider_prefix_in_body(&body)?;
        let target =
            provider::target_from_request_body(&body).unwrap_or(crate::source::TargetModel::Codex);
        if upstream_path == "responses/compact" {
            provider::validate_responses_compact_target(target)?;
        }
        if target == crate::source::TargetModel::Codex {
            provider::validate_codex_model_prefix(&body)?;
        }
        if target != crate::source::TargetModel::Codex {
            let body = if target == crate::source::TargetModel::MiniMax {
                crate::source::stringify_responses_input_arguments(body)
            } else {
                body
            };
            let response_mode = if target == crate::source::TargetModel::Custom {
                response::resolve_mode(&upstream_path, method, headers, &body)
            } else {
                crate::source::ResponseMode::Passthrough
            };
            let mut routed = provider::convert(target, upstream_path, uri, body);
            routed.response_mode = response_mode;
            return Ok(routed);
        }
        return Ok(codex::convert(upstream_path, uri, method, headers, body));
    }

    if upstream_path == "chat/completions" && *method == Method::POST {
        provider::validate_provider_prefix_in_body(&body)?;
        let target =
            provider::target_from_request_body(&body).unwrap_or(crate::source::TargetModel::Codex);
        if target == crate::source::TargetModel::Codex {
            provider::validate_codex_model_prefix(&body)?;
        }
        if matches!(
            target,
            crate::source::TargetModel::Glm | crate::source::TargetModel::Compatible
        ) {
            // These adapters have native Chat Completions dispatch and already
            // return Chat Completions-shaped responses.
            return Ok(provider::convert(target, upstream_path, uri, body));
        }

        // All other provider adapters use Responses internally. Convert both
        // the request path and body so the selected adapter receives the
        // protocol it implements; the outer handler converts its response
        // back to Chat Completions.
        let body = chat_bridge::request_body(body);
        let body = if target == crate::source::TargetModel::MiniMax {
            crate::source::stringify_responses_input_arguments(body)
        } else {
            body
        };
        if target == crate::source::TargetModel::Codex {
            return Ok(codex::convert(
                "responses".to_string(),
                uri,
                method,
                headers,
                body,
            ));
        }
        let response_mode = if target == crate::source::TargetModel::Custom {
            response::resolve_mode("responses", method, headers, &body)
        } else {
            crate::source::ResponseMode::Passthrough
        };
        let mut routed = provider::convert(target, "responses".to_string(), uri, body);
        routed.response_mode = response_mode;
        return Ok(routed);
    }

    if (upstream_path == "images/generations" || upstream_path == "videos/generations")
        && *method == Method::POST
    {
        provider::validate_provider_prefix_in_body(&body)?;
        let target =
            provider::target_from_request_body(&body).unwrap_or(crate::source::TargetModel::Codex);
        provider::validate_media_target(target)?;
        if target == crate::source::TargetModel::Codex {
            provider::validate_codex_model_prefix(&body)?;
        }
        if target != crate::source::TargetModel::Codex {
            return Ok(provider::convert(target, upstream_path, uri, body));
        }
    }

    Ok(codex::convert(upstream_path, uri, method, headers, body))
}

/// Lists OpenAI-compatible models exposed by the gateway.
#[utoipa::path(
    get,
    path = "/v1/models",
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "OpenAI-compatible model list",
            body = crate::source::openapi::OpenAiModelListResponse
        ),
        (
            status = 401,
            description = "Missing or invalid proxy API key",
            body = crate::source::openapi::OpenAiErrorResponse
        )
    )
)]
#[allow(dead_code)]
pub(crate) fn models_doc() {}

/// Returns one OpenAI-compatible model record by id.
#[utoipa::path(
    get,
    path = "/v1/models/{model_id}",
    params(("model_id" = String, Path, description = "Model id returned by /v1/models")),
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "OpenAI-compatible model",
            body = crate::source::openapi::OpenAiModel
        ),
        (
            status = 401,
            description = "Missing or invalid proxy API key",
            body = crate::source::openapi::OpenAiErrorResponse
        ),
        (
            status = 404,
            description = "Model was not found",
            body = crate::source::openapi::OpenAiErrorResponse
        )
    )
)]
#[allow(dead_code)]
pub(crate) fn model_doc() {}

/// Creates an OpenAI-compatible response. Set `stream=true` and `Accept: text/event-stream` for SSE streaming.
#[utoipa::path(
    post,
    path = "/v1/responses",
    request_body(
        content = crate::source::openapi::V1ResponsesCreateRequest,
        content_type = "application/json",
        description = "OpenAI-compatible responses payload"
    ),
    security(("bearer_auth" = [])),
    responses(
        (
            status = 200,
            description = "OpenAI-compatible response object",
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
pub(crate) fn responses_create_doc() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_to_target_uses_unified_catalog_for_v1_models() {
        let uri: Uri = "/v1/models".parse().unwrap();
        let routed = route_to_target(
            "/v1/models",
            &uri,
            &Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::UnifiedV1Models);
        assert_eq!(routed.upstream_path, "models");
    }

    #[test]
    fn head_model_catalog_routes_to_the_same_unified_handler_as_get() {
        for path in ["/v1/models", "/v1/models/grok-4.3"] {
            let uri: Uri = path.parse().unwrap();
            let routed =
                route_to_target(path, &uri, &Method::HEAD, &HeaderMap::new(), Bytes::new())
                    .unwrap();

            assert_eq!(routed.target, crate::source::TargetModel::UnifiedV1Models);
            assert_eq!(
                routed.upstream_path,
                path.strip_prefix("/v1/").unwrap(),
                "{path}"
            );
        }
    }

    #[test]
    fn route_to_target_preserves_v1_model_retrieve_id() {
        let uri: Uri = "/v1/models/grok-4.3".parse().unwrap();
        let routed = route_to_target(
            "/v1/models/grok-4.3",
            &uri,
            &Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::UnifiedV1Models);
        assert_eq!(routed.upstream_path, "models/grok-4.3");
    }

    #[test]
    fn route_to_target_uses_qwen_for_qwen_models() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let body = Bytes::from_static(br#"{"model":"qwen3.7-plus","input":"hi"}"#);
        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            body,
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Qwen);
        assert_eq!(routed.upstream_path, "responses");
    }

    #[test]
    fn route_to_target_uses_glm_for_openai_chat_completions() {
        let uri: Uri = "/v1/chat/completions".parse().unwrap();
        let body = Bytes::from_static(
            br#"{"model":"glm:glm-5.2","messages":[{"role":"user","content":"hi"}]}"#,
        );
        let routed = route_to_target(
            "/v1/chat/completions",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            body,
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Glm);
        assert_eq!(routed.upstream_path, "chat/completions");
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "glm-5.2");
    }

    #[test]
    fn route_to_target_bridges_codex_chat_completions_to_responses() {
        let uri: Uri = "/v1/chat/completions".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let body = Bytes::from_static(
            br#"{"model":"cod:gpt-5.6-luna","messages":[{"role":"user","content":"hi"}]}"#,
        );
        let routed =
            route_to_target("/v1/chat/completions", &uri, &Method::POST, &headers, body).unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Codex);
        assert_eq!(routed.upstream_path, "responses");
        assert!(matches!(
            routed.response_mode,
            crate::source::ResponseMode::SseToJson
        ));
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "gpt-5.6-luna");
        assert_eq!(body["input"][0]["content"][0]["text"], "hi");
        assert!(body.get("messages").is_none());
    }

    #[test]
    fn route_to_target_uses_native_gemini_for_standard_gemini_models() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let body = Bytes::from_static(br#"{"model":"gemini-2.5-pro","input":"hi"}"#);
        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            body,
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Gemini);
    }

    #[test]
    fn route_to_target_uses_provider_prefix_and_strips_it_for_upstream() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"agw:gemini-2.5-pro","input":"hi"}"#),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Antigravity);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "gemini-2.5-pro");
        assert_eq!(body["input"], "hi");

        let direct = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gem:gemini-2.5-pro","input":"hi"}"#),
        )
        .unwrap();

        assert_eq!(direct.target, crate::source::TargetModel::Gemini);
        let body: serde_json::Value = serde_json::from_slice(&direct.upstream_body).unwrap();
        assert_eq!(body["model"], "gemini-2.5-pro");

        let codex = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"cod:gpt-5.4","input":"hi"}"#),
        )
        .unwrap();

        assert_eq!(codex.target, crate::source::TargetModel::Codex);
        let body: serde_json::Value = serde_json::from_slice(&codex.upstream_body).unwrap();
        assert_eq!(body["model"], "gpt-5.4");
    }

    #[test]
    fn route_to_target_decodes_stringified_input_for_prefixed_provider() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let transcript = serde_json::json!([
            {
                "role": "user",
                "content": [{ "type": "input_text", "text": "resume this session" }]
            }
        ]);
        let request = serde_json::json!({
            "model": "qwn:qwen3-coder-plus",
            "input": transcript.to_string()
        });

        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::from_iter([(
                "content-type".parse().unwrap(),
                "application/json".parse().unwrap(),
            )]),
            Bytes::from(request.to_string()),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Qwen);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "qwen3-coder-plus");
        assert_eq!(body["input"], transcript);
    }

    #[test]
    fn route_to_target_decodes_stringified_input_before_codex_compat_conversion() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let transcript = serde_json::json!([
            {
                "role": "user",
                "content": [{ "type": "input_text", "text": "continue" }]
            }
        ]);
        let request = serde_json::json!({
            "model": "cod:gpt-5.4",
            "input": transcript.to_string()
        });

        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::from_iter([(
                "content-type".parse().unwrap(),
                "application/json".parse().unwrap(),
            )]),
            Bytes::from(request.to_string()),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Codex);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(body["input"], transcript);
    }

    #[test]
    fn route_to_target_objectifies_arguments_for_codex_upstream() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let request = serde_json::json!({
            "model": "cod:gpt-5.4",
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_1",
                    "arguments": "{\"cmd\":\"pwd\"}"
                }
            ]
        });

        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::from_iter([(
                "content-type".parse().unwrap(),
                "application/json".parse().unwrap(),
            )]),
            Bytes::from(request.to_string()),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Codex);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(
            body["input"][0]["arguments"],
            serde_json::json!({"cmd": "pwd"})
        );
    }

    #[test]
    fn route_to_target_preserves_function_call_argument_strings_for_codex_upstream() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let request = serde_json::json!({
            "model": "cod:gpt-5.4",
            "input": [
                {
                    "type": "function_call",
                    "name": "exec_command",
                    "call_id": "call_1",
                    "arguments": "{\"cmd\":\"pwd\"}"
                }
            ]
        });

        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::from_iter([(
                "content-type".parse().unwrap(),
                "application/json".parse().unwrap(),
            )]),
            Bytes::from(request.to_string()),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Codex);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(body["input"][0]["arguments"], "{\"cmd\":\"pwd\"}");
    }

    #[test]
    fn route_to_target_stringifies_arguments_for_minimax_upstream() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let request = serde_json::json!({
            "model": "min:MiniMax-M3",
            "input": [
                {
                    "type": "function_call",
                    "name": "exec_command",
                    "call_id": "call_1",
                    "arguments": { "cmd": "pwd" }
                }
            ]
        });

        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from(request.to_string()),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::MiniMax);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "MiniMax-M3");
        assert_eq!(
            body["input"][0]["arguments"],
            serde_json::json!("{\"cmd\":\"pwd\"}")
        );
    }

    #[test]
    fn route_to_target_uses_custom_model_prefix_and_strips_it_for_lookup() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let routed = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &headers,
            Bytes::from_static(br#"{"model":"ctm:workhorse","input":"hi"}"#),
        )
        .unwrap();

        assert_eq!(routed.target, crate::source::TargetModel::Custom);
        let body: serde_json::Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(body["model"], "workhorse");
        assert_eq!(body["input"], "hi");
        assert_eq!(routed.response_mode, crate::source::ResponseMode::SseToJson);
    }

    #[test]
    fn custom_responses_preserve_requested_streaming_and_chat_bridge_mode() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());

        let buffered = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &headers,
            Bytes::from_static(br#"{"model":"ctm:workhorse","input":"hi","stream":false}"#),
        )
        .unwrap();
        assert_eq!(buffered.upstream_path, "responses");
        assert_eq!(
            buffered.response_mode,
            crate::source::ResponseMode::SseToJson
        );

        let streaming = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &headers,
            Bytes::from_static(br#"{"model":"ctm:workhorse","input":"hi","stream":true}"#),
        )
        .unwrap();
        assert_eq!(
            streaming.response_mode,
            crate::source::ResponseMode::Passthrough
        );

        let chat_uri: Uri = "/v1/chat/completions".parse().unwrap();
        let chat = route_to_target(
            "/v1/chat/completions",
            &chat_uri,
            &Method::POST,
            &headers,
            Bytes::from_static(
                br#"{"model":"ctm:workhorse","messages":[{"role":"user","content":"hi"}]}"#,
            ),
        )
        .unwrap();
        assert_eq!(chat.target, crate::source::TargetModel::Custom);
        assert_eq!(chat.upstream_path, "responses");
        assert_eq!(chat.response_mode, crate::source::ResponseMode::SseToJson);
    }

    #[test]
    fn route_to_target_rejects_invalid_provider_prefix_syntax() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let spaced = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"agw: gemini-2.5-pro","input":"hi"}"#),
        )
        .unwrap_err();
        assert_eq!(spaced.status, axum::http::StatusCode::BAD_REQUEST);

        let long = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gemini:gemini-2.5-pro","input":"hi"}"#),
        )
        .unwrap_err();
        assert_eq!(long.status, axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn ac_007_rejects_claude_model_ids_explicitly_forced_to_codex() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        let error = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"cod:claude-sonnet-5","input":"hello"}"#),
        )
        .unwrap_err();

        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(error.message.contains("Codex-compatible model"));
    }

    #[test]
    fn ac_007_rejects_compact_requests_for_providers_without_a_compact_adapter() {
        let uri: Uri = "/v1/responses/compact".parse().unwrap();
        for model in ["gem:gemini-2.5-pro", "min:MiniMax-M3", "ctm:workhorse"] {
            let body = serde_json::json!({"model": model, "input": "hello"});
            let error = route_to_target(
                "/v1/responses/compact",
                &uri,
                &Method::POST,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&body).unwrap()),
            )
            .unwrap_err();
            assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST, "{model}");
            assert!(error.message.contains("responses/compact"), "{model}");
        }

        let codex_uri: Uri = "/v1/responses/compact".parse().unwrap();
        let codex = route_to_target(
            "/v1/responses/compact",
            &codex_uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"cod:gpt-5.4","input":"hello"}"#),
        )
        .unwrap();
        assert_eq!(codex.target, crate::source::TargetModel::Codex);
        assert_eq!(codex.upstream_path, "responses/compact");

        let agw = route_to_target(
            "/v1/responses/compact",
            &codex_uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"agw:gemini-3-pro","input":"hello"}"#),
        )
        .unwrap();
        assert_eq!(agw.target, crate::source::TargetModel::Antigravity);
        assert_eq!(agw.upstream_path, "responses/compact");
    }

    #[test]
    fn ac_007_rejects_media_requests_for_providers_without_media_adapters() {
        for (path, model) in [
            ("/v1/images/generations", "gem:gemini-2.5-pro"),
            ("/v1/videos/generations", "agw:gemini-3-pro"),
            ("/v1/images/generations", "ctm:workhorse"),
        ] {
            let uri: Uri = path.parse().unwrap();
            let body = serde_json::json!({"model": model, "prompt": "a cup"});
            let error = route_to_target(
                path,
                &uri,
                &Method::POST,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&body).unwrap()),
            )
            .unwrap_err();
            assert_eq!(
                error.status,
                axum::http::StatusCode::BAD_REQUEST,
                "{path} {model}"
            );
            assert!(error.message.contains("image or video"), "{path} {model}");
        }
    }

    #[test]
    fn route_to_target_uses_claude_for_claude_and_antigravity_for_special_gemini_models() {
        let uri: Uri = "/v1/responses".parse().unwrap();

        let claude = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"claude-sonnet-4-5","input":"hi"}"#),
        )
        .unwrap();
        assert_eq!(claude.target, crate::source::TargetModel::Claude);

        let agw_gemini = route_to_target(
            "/v1/responses",
            &uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"gemini-3-pro-image","input":"hi"}"#),
        )
        .unwrap();
        assert_eq!(agw_gemini.target, crate::source::TargetModel::Antigravity);
    }

    #[test]
    fn route_to_target_routes_minimax_media_endpoints() {
        let image_uri: Uri = "/v1/images/generations".parse().unwrap();
        let image = route_to_target(
            "/v1/images/generations",
            &image_uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"min:image-01-live","prompt":"a cup"}"#),
        )
        .unwrap();
        assert_eq!(image.target, crate::source::TargetModel::MiniMax);
        assert_eq!(image.upstream_path, "images/generations");
        let image_body: serde_json::Value = serde_json::from_slice(&image.upstream_body).unwrap();
        assert_eq!(image_body["model"], "image-01-live");

        let video_uri: Uri = "/v1/videos/generations".parse().unwrap();
        let video = route_to_target(
            "/v1/videos/generations",
            &video_uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"min:MiniMax-H3","prompt":"a cup rotates"}"#),
        )
        .unwrap();
        assert_eq!(video.target, crate::source::TargetModel::MiniMax);
        assert_eq!(video.upstream_path, "videos/generations");

        let legacy_video = route_to_target(
            "/v1/videos/generations",
            &video_uri,
            &Method::POST,
            &HeaderMap::new(),
            Bytes::from_static(br#"{"model":"min:MiniMax-Hailuo-2.3","prompt":"a cup rotates"}"#),
        )
        .unwrap();
        assert_eq!(legacy_video.target, crate::source::TargetModel::MiniMax);
        let legacy_body: serde_json::Value =
            serde_json::from_slice(&legacy_video.upstream_body).unwrap();
        assert_eq!(legacy_body["model"], "MiniMax-Hailuo-2.3");

        let status_uri: Uri = "/v1/videos/task_123".parse().unwrap();
        let status = route_to_target(
            "/v1/videos/task_123",
            &status_uri,
            &Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
        )
        .unwrap();
        assert_eq!(status.target, crate::source::TargetModel::MiniMax);
        assert_eq!(status.upstream_path, "videos/task_123");
    }
}
