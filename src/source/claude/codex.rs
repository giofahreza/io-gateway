use axum::http::{HeaderMap, Method, StatusCode, Uri};
use bytes::Bytes;
use serde_json::{json, Map, Value};

use crate::source::claude::response::resolve_messages_mode;
use crate::source::{RouteError, RoutedRequest, TargetModel};

/// Convert an Anthropic Messages request into the Responses request accepted
/// by the Codex upstream. The model's provider prefix is gateway routing
/// metadata and must not reach the upstream model field.
pub fn convert_messages(
    uri: &Uri,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<RoutedRequest, RouteError> {
    let response_mode = resolve_messages_mode(headers, &body);
    let body = crate::source::v1::provider::strip_provider_prefix_from_body(body);
    let upstream_body = convert_claude_messages_body(&body)?;
    // Apply the same Codex-specific normalization used by the V1 route. In
    // particular, the Codex upstream rejects `max_output_tokens`, so the
    // Anthropic `max_tokens` field cannot be forwarded on this bridge.
    let upstream_body =
        crate::source::v1::codex::convert_openai_compat_body_to_codex(headers, upstream_body);

    Ok(RoutedRequest {
        target: TargetModel::Codex,
        upstream_path: "responses".to_string(),
        upstream_query: uri.query().map(str::to_string),
        upstream_body,
        response_mode,
    })
}

fn convert_claude_messages_body(body: &Bytes) -> Result<Bytes, RouteError> {
    let request: Value = serde_json::from_slice(body).map_err(|_| invalid_messages_request())?;
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or_else(invalid_messages_request)?;
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(invalid_messages_request)?;

    let instructions = system_text(request.get("system"));
    let mut input = Vec::new();
    for message in messages {
        append_message_input(&mut input, message);
    }
    if input.is_empty() {
        return Err(RouteError {
            status: StatusCode::BAD_REQUEST,
            message: "messages must contain text or tool content",
        });
    }

    let mut output = Map::new();
    output.insert("model".into(), Value::String(model.to_string()));
    output.insert(
        "instructions".into(),
        Value::String(if instructions.trim().is_empty() {
            "You are a helpful coding assistant.".to_string()
        } else {
            instructions
        }),
    );
    output.insert("input".into(), Value::Array(input));
    output.insert("store".into(), Value::Bool(false));
    output.insert("stream".into(), Value::Bool(true));
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        let tools = tools.iter().filter_map(convert_tool).collect::<Vec<_>>();
        if !tools.is_empty() {
            output.insert("tools".into(), Value::Array(tools));
        }
    }
    if let Some(choice) = request.get("tool_choice").and_then(convert_tool_choice) {
        output.insert("tool_choice".into(), choice);
    }
    if let Some(parallel) = request.get("parallel_tool_calls") {
        output.insert("parallel_tool_calls".into(), parallel.clone());
    }

    serde_json::to_vec(&Value::Object(output))
        .map(Bytes::from)
        .map_err(|_| RouteError {
            status: StatusCode::BAD_REQUEST,
            message: "messages request could not be converted",
        })
}

fn append_message_input(input: &mut Vec<Value>, message: &Value) {
    let role = match message.get("role").and_then(Value::as_str) {
        Some("assistant") => "assistant",
        Some("user") => "user",
        _ => return,
    };
    let content = message.get("content");
    if let Some(text) = content.and_then(Value::as_str) {
        if !text.is_empty() {
            input.push(json!({
                "type": "message",
                "role": role,
                "content": [{"type": input_text_type(role), "text": text}]
            }));
        }
        return;
    }

    let Some(blocks) = content.and_then(Value::as_array) else {
        return;
    };
    let mut content_parts = Vec::new();
    let flush = |input: &mut Vec<Value>, parts: &mut Vec<Value>| {
        if !parts.is_empty() {
            input.push(json!({
                "type": "message",
                "role": role,
                "content": std::mem::take(parts)
            }));
        }
    };

    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    content_parts.push(json!({"type": input_text_type(role), "text": text}));
                }
            }
            Some("image") => {
                if let Some(image) = convert_image(block) {
                    content_parts.push(image);
                }
            }
            Some("tool_use") if role == "assistant" => {
                flush(input, &mut content_parts);
                let Some(call_id) = block.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(name) = block.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let arguments = block.get("input").cloned().unwrap_or_else(|| json!({}));
                input.push(json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments.to_string()
                }));
            }
            Some("tool_result") if role == "user" => {
                flush(input, &mut content_parts);
                let Some(call_id) = block.get("tool_use_id").and_then(Value::as_str) else {
                    continue;
                };
                let output_text = block
                    .get("content")
                    .map(content_to_text)
                    .unwrap_or_default();
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output_text
                }));
            }
            _ => {}
        }
    }
    flush(input, &mut content_parts);
}

fn input_text_type(role: &str) -> &'static str {
    if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    }
}

fn convert_image(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    match source.get("type").and_then(Value::as_str)? {
        "base64" => {
            let media_type = source.get("media_type").and_then(Value::as_str)?;
            let data = source.get("data").and_then(Value::as_str)?;
            Some(json!({
                "type": "input_image",
                "image_url": format!("data:{media_type};base64,{data}")
            }))
        }
        "url" => Some(json!({
            "type": "input_image",
            "image_url": source.get("url")?.as_str()?
        })),
        _ => None,
    }
}

fn content_to_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn system_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                (block.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| block.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(block)) if block.get("type").and_then(Value::as_str) == Some("text") => {
            block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }
        _ => String::new(),
    }
}

fn convert_tool(tool: &Value) -> Option<Value> {
    let name = tool.get("name")?.as_str()?;
    let mut output = Map::new();
    output.insert("type".into(), Value::String("function".into()));
    output.insert("name".into(), Value::String(name.to_string()));
    if let Some(description) = tool.get("description") {
        output.insert("description".into(), description.clone());
    }
    if let Some(schema) = tool.get("input_schema") {
        output.insert("parameters".into(), schema.clone());
    }
    Some(Value::Object(output))
}

fn convert_tool_choice(choice: &Value) -> Option<Value> {
    match choice.get("type").and_then(Value::as_str)? {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => Some(json!({
            "type": "function",
            "name": choice.get("name")?.as_str()?
        })),
        _ => None,
    }
}

fn invalid_messages_request() -> RouteError {
    RouteError {
        status: StatusCode::BAD_REQUEST,
        message: "invalid Claude Messages request",
    }
}

pub fn convert_passthrough(
    upstream_path: String,
    uri: &Uri,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
) -> RoutedRequest {
    let is_responses_post = upstream_path == "responses" && *method == Method::POST;
    let upstream_body = if is_responses_post {
        convert_claude_responses_body(
            headers,
            crate::source::v1::provider::strip_provider_prefix_from_body(body),
        )
    } else {
        body
    };
    RoutedRequest {
        target: TargetModel::Codex,
        response_mode: crate::source::ResponseMode::Passthrough,
        upstream_path,
        upstream_query: uri.query().map(str::to_string),
        upstream_body,
    }
}

fn convert_claude_responses_body(headers: &HeaderMap, body: Bytes) -> Bytes {
    if let Some(content_type) = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
    {
        if !content_type
            .to_ascii_lowercase()
            .contains("application/json")
        {
            return body;
        }
    } else {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    if let Some(object) = value.as_object_mut() {
        if !object
            .get("instructions")
            .is_some_and(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
        {
            let instructions = system_text(object.get("system"));
            object.insert(
                "instructions".into(),
                Value::String(if instructions.trim().is_empty() {
                    "You are a helpful coding assistant.".into()
                } else {
                    instructions
                }),
            );
        }
        object.remove("system");
        object.remove("messages");
        object.remove("max_tokens");
        object.remove("anthropic_version");
        object.remove("stop_sequences");
        return serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_claude_messages_and_tools_for_codex_responses() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let uri: Uri = "/claude/v1/messages?beta=true".parse().unwrap();
        let body = Bytes::from_static(br#"{
            "model":"cod:gpt-5.4",
            "stream":true,
            "system":[{"type":"text","text":"Follow the project rules."}],
            "messages":[
              {"role":"user","content":[{"type":"text","text":"Run this tool."}]},
              {"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"exec_command","input":{"cmd":"pwd"}}]},
              {"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"/tmp"}]}
            ],
            "tools":[{"name":"exec_command","description":"Run a command","input_schema":{"type":"object"}}],
            "tool_choice":{"type":"auto"},
            "metadata":{"user_id":"claude-code"},
            "max_tokens":4096
        }"#);

        let routed = convert_messages(&uri, &headers, body).unwrap();
        assert_eq!(routed.target, TargetModel::Codex);
        assert_eq!(routed.upstream_path, "responses");
        assert_eq!(routed.upstream_query.as_deref(), Some("beta=true"));
        assert_eq!(
            routed.response_mode,
            crate::source::ResponseMode::ClaudeMessagesSse
        );

        let value: Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(value["model"], "gpt-5.4");
        assert_eq!(value["instructions"], "Follow the project rules.");
        assert_eq!(value["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(value["input"][1]["type"], "function_call");
        assert_eq!(value["input"][1]["call_id"], "tool_1");
        assert_eq!(value["input"][2]["type"], "function_call_output");
        assert_eq!(value["input"][2]["output"], "/tmp");
        assert_eq!(value["tools"][0]["parameters"]["type"], "object");
        assert!(value.get("max_output_tokens").is_none());
        assert!(value.get("metadata").is_none());
    }

    #[test]
    fn claude_messages_does_not_send_codex_rejected_output_limit() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let uri: Uri = "/claude/v1/messages".parse().unwrap();
        let routed = convert_messages(
            &uri,
            &headers,
            Bytes::from_static(
                br#"{"model":"cod:gpt-5.4","messages":[{"role":"user","content":"hello"}],"max_tokens":4096}"#,
            ),
        )
        .unwrap();

        let value: Value = serde_json::from_slice(&routed.upstream_body).unwrap();
        assert_eq!(value["model"], "gpt-5.4");
        assert!(value.get("max_output_tokens").is_none());
    }

    #[test]
    fn converts_tool_choice_to_responses_format() {
        assert_eq!(
            convert_tool_choice(&json!({"type":"tool","name":"exec_command"})),
            Some(json!({"type":"function","name":"exec_command"}))
        );
        assert_eq!(
            convert_tool_choice(&json!({"type":"any"})),
            Some(json!("required"))
        );
    }
}
