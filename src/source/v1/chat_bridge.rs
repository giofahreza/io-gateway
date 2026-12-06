//! Providers that expose the Responses API can serve `/v1/chat/completions`
//! clients through this bridge: requests are rewritten as Responses requests
//! and replies are converted back to Chat Completions shape.
//!
//! Sampling parameters, token limits and `response_format` are not forwarded.

use std::collections::VecDeque;

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt};
use serde_json::{json, Value};

use crate::source::v1::multimodal::extract_image_url;

/// Rewrites a Chat Completions request body as a Responses request body.
pub fn request_body(body: Bytes) -> Bytes {
    let Ok(Value::Object(chat)) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };

    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for message in chat
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = content_text(&message["content"]);
        match message["role"].as_str() {
            Some("system" | "developer") => instructions.push(text),
            Some("user") => input.push(json!({
                "role": "user",
                "content": user_parts(&message["content"]),
            })),
            Some("assistant") => {
                if !text.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call["id"],
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    }));
                }
            }
            Some("tool") => input.push(json!({
                "type": "function_call_output",
                "call_id": message["tool_call_id"],
                "output": text,
            })),
            _ => {}
        }
    }

    let mut request = json!({"model": chat.get("model"), "input": input});
    for key in ["stream", "parallel_tool_calls"] {
        if let Some(value) = chat.get(key) {
            request[key] = value.clone();
        }
    }
    if !instructions.is_empty() {
        request["instructions"] = json!(instructions.join("\n\n"));
    }
    if let Some(effort) = chat.get("reasoning_effort") {
        request["reasoning"] = json!({"effort": effort});
    }
    let tools = function_tools(chat.get("tools"));
    if !tools.is_empty() {
        request["tools"] = Value::Array(tools);
    }
    match chat.get("tool_choice") {
        Some(choice) if choice.is_object() => {
            request["tool_choice"] =
                json!({"type": "function", "name": choice["function"]["name"]});
        }
        Some(choice) => request["tool_choice"] = choice.clone(),
        None => {}
    }
    Bytes::from(request.to_string())
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

fn user_parts(content: &Value) -> Vec<Value> {
    match content {
        Value::String(text) => vec![json!({"type": "input_text", "text": text})],
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part["type"].as_str() {
                Some("text") => Some(json!({"type": "input_text", "text": part["text"]})),
                Some("image_url") => extract_image_url(part)
                    .map(|url| json!({"type": "input_image", "image_url": url})),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn function_tools(tools: Option<&Value>) -> Vec<Value> {
    tools
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tool| tool["type"] == "function")
        .map(|tool| {
            let mut out = json!({"type": "function"});
            for key in ["name", "description", "parameters", "strict"] {
                if let Some(value) = tool["function"].get(key) {
                    out[key] = value.clone();
                }
            }
            out
        })
        .collect()
}

/// Converts the gateway's Responses reply (JSON or SSE) into Chat Completions
/// shape. Error replies are already OpenAI-style JSON and pass through.
pub async fn convert_response(response: Response) -> Response {
    if !response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    let is_sse = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    if is_sse {
        return Response::from_parts(parts, Body::from_stream(chat_stream(body)));
    }

    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return (
            StatusCode::BAD_GATEWAY,
            [("Content-Type", "application/json")],
            crate::source::v1::response::openai_error_body(
                "failed to read upstream body",
                "server_error",
                None,
            ),
        )
            .into_response();
    };
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(response) => {
            parts.headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            Body::from(chat_completion(&response).to_string())
        }
        Err(_) => Body::from(bytes),
    };
    Response::from_parts(parts, body)
}

fn chat_completion(response: &Value) -> Value {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for item in response["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if let Some(part_text) = part["text"].as_str() {
                        text.push_str(part_text);
                    }
                }
            }
            Some("function_call") => tool_calls.push(json!({
                "id": item["call_id"],
                "type": "function",
                "function": {"name": item["name"], "arguments": item["arguments"]},
            })),
            _ => {}
        }
    }

    let has_tool_calls = !tool_calls.is_empty();
    let content = if text.is_empty() && has_tool_calls {
        Value::Null
    } else {
        Value::String(text)
    };
    let mut message = json!({"role": "assistant", "content": content});
    if has_tool_calls {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    json!({
        "id": response["id"],
        "object": "chat.completion",
        "created": response["created_at"],
        "model": response["model"],
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason(response, has_tool_calls),
        }],
        "usage": usage(response),
    })
}

fn finish_reason(response: &Value, has_tool_calls: bool) -> &'static str {
    if has_tool_calls {
        "tool_calls"
    } else if response["incomplete_details"]["reason"] == "max_output_tokens" {
        "length"
    } else {
        "stop"
    }
}

fn usage(response: &Value) -> Value {
    let tokens = |key: &str| response["usage"][key].as_u64().unwrap_or(0);
    json!({
        "prompt_tokens": tokens("input_tokens"),
        "completion_tokens": tokens("output_tokens"),
        "total_tokens": tokens("total_tokens"),
    })
}

/// Translates Responses SSE events into `chat.completion.chunk` events.
struct ChatChunks {
    id: Value,
    model: Value,
    created: Value,
    started: bool,
    finished: bool,
    tool_items: Vec<String>,
    queued: VecDeque<Bytes>,
}

impl ChatChunks {
    fn new() -> Self {
        Self {
            id: json!(format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())),
            model: Value::Null,
            created: json!(chrono::Utc::now().timestamp()),
            started: false,
            finished: false,
            tool_items: Vec::new(),
            queued: VecDeque::new(),
        }
    }

    fn push(&mut self, value: &Value) {
        self.queued
            .push_back(Bytes::from(format!("data: {value}\n\n")));
    }

    fn finish(&mut self) {
        self.queued
            .push_back(Bytes::from_static(b"data: [DONE]\n\n"));
        self.finished = true;
    }

    fn chunk(&self, delta: Value, finish_reason: Value) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        })
    }

    fn event(&mut self, raw: &[u8]) {
        if self.finished {
            return;
        }
        if let Some(message) = crate::sse_terminal_error_from_event(raw) {
            self.push(&json!({"error": {"message": message, "type": "server_error"}}));
            self.finish();
            return;
        }
        let Some(event) = crate::sse_event_json_value(raw) else {
            return;
        };
        let response = &event["response"];
        if event["type"] == "response.created" {
            self.id = response["id"].clone();
            self.model = response["model"].clone();
            self.created = response["created_at"].clone();
        }
        if !self.started {
            self.started = true;
            let role = self.chunk(json!({"role": "assistant", "content": ""}), Value::Null);
            self.push(&role);
        }

        match event["type"].as_str() {
            Some("response.output_text.delta") => {
                let chunk = self.chunk(json!({"content": event["delta"]}), Value::Null);
                self.push(&chunk);
            }
            Some("response.output_item.added") if event["item"]["type"] == "function_call" => {
                let item = &event["item"];
                let index = self.tool_items.len();
                self.tool_items
                    .push(item["id"].as_str().unwrap_or_default().to_string());
                let chunk = self.chunk(
                    json!({"tool_calls": [{
                        "index": index,
                        "id": item["call_id"],
                        "type": "function",
                        "function": {"name": item["name"], "arguments": ""},
                    }]}),
                    Value::Null,
                );
                self.push(&chunk);
            }
            Some("response.function_call_arguments.delta") => {
                let item_id = event["item_id"].as_str().unwrap_or_default();
                if let Some(index) = self.tool_items.iter().position(|id| id == item_id) {
                    let chunk = self.chunk(
                        json!({"tool_calls": [{
                            "index": index,
                            "function": {"arguments": event["delta"]},
                        }]}),
                        Value::Null,
                    );
                    self.push(&chunk);
                }
            }
            Some("response.completed" | "response.incomplete") => {
                let reason = finish_reason(response, !self.tool_items.is_empty());
                let mut last = self.chunk(json!({}), json!(reason));
                last["usage"] = usage(response);
                self.push(&last);
                self.finish();
            }
            _ => {}
        }
    }
}

fn chat_stream(body: Body) -> impl Stream<Item = Result<Bytes, axum::Error>> {
    stream::try_unfold(
        (
            Box::pin(body.into_data_stream()),
            Vec::<u8>::new(),
            ChatChunks::new(),
        ),
        |(mut upstream, mut buffer, mut chunks)| async move {
            loop {
                if let Some(bytes) = chunks.queued.pop_front() {
                    return Ok(Some((bytes, (upstream, buffer, chunks))));
                }
                if chunks.finished {
                    return Ok(None);
                }
                match upstream.next().await {
                    Some(Ok(bytes)) => {
                        buffer.extend_from_slice(&bytes);
                        while let Some((end, delimiter_len)) =
                            crate::find_sse_event_boundary(&buffer)
                        {
                            let raw: Vec<u8> = buffer.drain(..end + delimiter_len).collect();
                            chunks.event(&raw[..end]);
                        }
                    }
                    Some(Err(err)) => return Err(err),
                    None => {
                        if !buffer.is_empty() {
                            chunks.event(&std::mem::take(&mut buffer));
                        }
                        chunks.finished = true;
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_maps_messages_tools_and_drops_unsupported_fields() {
        let body = Bytes::from(
            json!({
                "model": "cod:gpt-5.6-luna",
                "max_tokens": 5,
                "temperature": 0.2,
                "reasoning_effort": "low",
                "messages": [
                    {"role": "system", "content": "be brief"},
                    {"role": "user", "content": [
                        {"type": "text", "text": "weather?"},
                        {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
                    ]},
                    {"role": "assistant", "content": null, "tool_calls": [{
                        "id": "call_1", "type": "function",
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"},
                    }]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
                ],
                "tools": [{"type": "function", "function": {
                    "name": "get_weather", "description": "d", "parameters": {"type": "object"},
                }}],
                "tool_choice": {"type": "function", "function": {"name": "get_weather"}},
            })
            .to_string(),
        );

        let out: Value = serde_json::from_slice(&request_body(body)).unwrap();

        assert_eq!(out["model"], "cod:gpt-5.6-luna");
        assert_eq!(out["instructions"], "be brief");
        assert_eq!(out["reasoning"], json!({"effort": "low"}));
        assert!(out.get("max_tokens").is_none() && out.get("temperature").is_none());
        assert_eq!(
            out["input"],
            json!([
                {"role": "user", "content": [
                    {"type": "input_text", "text": "weather?"},
                    {"type": "input_image", "image_url": "https://x/y.png"},
                ]},
                {"type": "function_call", "call_id": "call_1", "name": "get_weather",
                 "arguments": "{\"city\":\"Paris\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "sunny"},
            ])
        );
        assert_eq!(
            out["tools"],
            json!([{"type": "function", "name": "get_weather", "description": "d",
                    "parameters": {"type": "object"}}])
        );
        assert_eq!(
            out["tool_choice"],
            json!({"type": "function", "name": "get_weather"})
        );
    }

    #[test]
    fn completion_maps_text_tool_calls_and_usage() {
        let text = chat_completion(&json!({
            "id": "resp_1", "created_at": 7, "model": "m", "status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
            "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5},
        }));
        assert_eq!(text["choices"][0]["message"]["content"], "ok");
        assert_eq!(text["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            text["usage"],
            json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5})
        );

        let tools = chat_completion(&json!({
            "output": [{"type": "function_call", "call_id": "call_1",
                        "name": "f", "arguments": "{}"}],
        }));
        assert_eq!(tools["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(tools["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(
            tools["choices"][0]["message"]["tool_calls"],
            json!([{"id": "call_1", "type": "function",
                    "function": {"name": "f", "arguments": "{}"}}])
        );
    }

    #[tokio::test]
    async fn stream_converts_text_and_tool_events_across_chunk_boundaries() {
        let events = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"m\",\"created_at\":7}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"f\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{}\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}}\n\n",
        );
        // Split mid-event so buffering across upstream chunks is exercised.
        let (first, second) = events.split_at(events.len() / 2);
        let upstream = Body::from_stream(stream::iter([
            Ok::<_, std::io::Error>(Bytes::from(first.to_string())),
            Ok(Bytes::from(second.to_string())),
        ]));

        let out: Vec<Bytes> = chat_stream(upstream)
            .map(|chunk| chunk.unwrap())
            .collect()
            .await;
        let out: Vec<String> = out
            .iter()
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect();

        assert_eq!(out.last().unwrap(), "data: [DONE]\n\n");
        let json_of = |chunk: &String| -> Value {
            serde_json::from_str(chunk.strip_prefix("data: ").unwrap().trim()).unwrap()
        };
        let delta = |index: usize| json_of(&out[index])["choices"][0]["delta"].clone();
        assert_eq!(delta(0), json!({"role": "assistant", "content": ""}));
        assert_eq!(delta(1), json!({"content": "Hel"}));
        assert_eq!(delta(2)["tool_calls"][0]["id"], "call_1");
        assert_eq!(delta(3)["tool_calls"][0]["function"]["arguments"], "{}");
        let last = json_of(&out[out.len() - 2]);
        assert_eq!(last["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(last["usage"]["total_tokens"], 3);
        assert_eq!(last["id"], "resp_1");
    }
}
