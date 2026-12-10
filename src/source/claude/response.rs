use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::pin::Pin;

use axum::http::HeaderMap;
use bytes::{Bytes, BytesMut};
use futures_util::{stream, Stream, StreamExt};
use serde_json::{json, Value};

use crate::source::ResponseMode;

pub fn resolve_messages_mode(headers: &HeaderMap, body: &Bytes) -> ResponseMode {
    if crate::source::wants_stream(headers, body) {
        ResponseMode::ClaudeMessagesSse
    } else {
        ResponseMode::SseToClaudeMessagesJson
    }
}

/// The Claude Messages bridge always asks Codex Responses to stream. Some
/// Codex upstreams label that SSE body as `text/plain`, so the response mode
/// is also authoritative when deciding how to consume it.
pub fn upstream_is_sse(response_mode: ResponseMode, content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| value.contains("text/event-stream"))
        || matches!(
            response_mode,
            ResponseMode::ClaudeMessagesSse | ResponseMode::SseToClaudeMessagesJson
        )
}

/// Convert a completed Responses API object to the JSON shape returned by
/// Anthropic's Messages endpoint.
pub fn response_json_to_message(response: &Value, fallback_model: &str) -> Value {
    let mut content = Vec::new();
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let mut has_tool = false;

    for item in output {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match part.get("type").and_then(Value::as_str) {
                        Some("output_text" | "text") => {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                content.push(json!({"type":"text","text":text}));
                            }
                        }
                        Some("refusal") => {
                            if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                                content.push(json!({"type":"text","text":text}));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("function_call") => {
                has_tool = true;
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|value| serde_json::from_str::<Value>(value).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                content.push(json!({
                    "type": "tool_use",
                    "id": item.get("call_id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or("tool_unknown"),
                    "name": item.get("name").and_then(Value::as_str).unwrap_or("tool"),
                    "input": arguments
                }));
            }
            _ => {}
        }
    }

    let status = response
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let stop_reason = if status == "incomplete" {
        Some("max_tokens")
    } else if has_tool {
        Some("tool_use")
    } else {
        Some("end_turn")
    };
    let usage = response.get("usage").cloned().unwrap_or_else(|| json!({}));

    json!({
        "id": response.get("id").and_then(Value::as_str).unwrap_or("msg_codex"),
        "type": "message",
        "role": "assistant",
        "model": response.get("model").and_then(Value::as_str).unwrap_or(fallback_model),
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            "output_tokens": usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0)
        }
    })
}

pub fn response_json_to_sse(response: &Value, fallback_model: &str) -> Bytes {
    let message = response_json_to_message(response, fallback_model);
    let mut output = Vec::new();
    let mut start = message.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"]["output_tokens"] = json!(0);
    output.push(anthropic_event(
        "message_start",
        json!({"type":"message_start","message":start}),
    ));

    for (index, block) in message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let index = index as u64;
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                output.push(anthropic_event("content_block_start", json!({
                    "type":"content_block_start","index":index,"content_block":{"type":"text","text":""}
                })));
                if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    output.push(anthropic_event("content_block_delta", json!({
                        "type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}
                    })));
                }
            }
            Some("tool_use") => {
                output.push(anthropic_event("content_block_start", json!({
                    "type":"content_block_start","index":index,
                    "content_block":{"type":"tool_use","id":block["id"],"name":block["name"],"input":{}}
                })));
                let arguments = block
                    .get("input")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "{}".to_string());
                output.push(anthropic_event(
                    "content_block_delta",
                    json!({
                        "type":"content_block_delta","index":index,
                        "delta":{"type":"input_json_delta","partial_json":arguments}
                    }),
                ));
            }
            _ => continue,
        }
        output.push(anthropic_event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":index}),
        ));
    }

    output.push(anthropic_event("message_delta", json!({
        "type":"message_delta",
        "delta":{"stop_reason":message["stop_reason"],"stop_sequence":null},
        "usage":{"output_tokens":message.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0)}
    })));
    output.push(anthropic_event(
        "message_stop",
        json!({"type":"message_stop"}),
    ));
    Bytes::from(
        output
            .into_iter()
            .map(|event| String::from_utf8_lossy(&event).into_owned())
            .collect::<Vec<_>>()
            .join(""),
    )
}

/// Incrementally adapt Codex Responses SSE events to Anthropic Messages SSE.
/// The request path stays streaming so Claude Code can begin displaying text
/// and running tools as soon as the upstream finishes each block.
pub fn codex_sse_stream<S>(
    input: S,
    fallback_model: String,
) -> impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, io::Error>> + Send + 'static,
{
    stream::unfold(
        StreamState {
            input: Box::pin(input),
            converter: ResponsesToAnthropicSse::new(fallback_model),
            queued: VecDeque::new(),
            input_done: false,
        },
        |mut state| async move {
            loop {
                if let Some(chunk) = state.queued.pop_front() {
                    return Some((Ok(chunk), state));
                }
                if state.input_done {
                    return None;
                }
                match state.input.as_mut().next().await {
                    Some(Ok(chunk)) => state.queued.extend(state.converter.push(&chunk)),
                    Some(Err(err)) => {
                        state.input_done = true;
                        return Some((Err(err), state));
                    }
                    None => {
                        state.input_done = true;
                        state.queued.extend(state.converter.finish());
                    }
                }
            }
        },
    )
}

struct StreamState<S> {
    input: Pin<Box<S>>,
    converter: ResponsesToAnthropicSse,
    queued: VecDeque<Bytes>,
    input_done: bool,
}

struct ResponsesToAnthropicSse {
    buffer: BytesMut,
    fallback_model: String,
    message_started: bool,
    terminal: bool,
    message_id: String,
    model: String,
    input_tokens: u64,
    text_blocks: BTreeMap<(u64, u64), u64>,
    tool_blocks: BTreeMap<u64, (u64, bool)>,
    open_blocks: BTreeSet<u64>,
    next_block_index: u64,
    used_tool: bool,
}

impl ResponsesToAnthropicSse {
    fn new(fallback_model: String) -> Self {
        Self {
            buffer: BytesMut::new(),
            model: fallback_model.clone(),
            fallback_model,
            message_started: false,
            terminal: false,
            message_id: String::new(),
            input_tokens: 0,
            text_blocks: BTreeMap::new(),
            tool_blocks: BTreeMap::new(),
            open_blocks: BTreeSet::new(),
            next_block_index: 0,
            used_tool: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<Bytes> {
        self.buffer.extend_from_slice(bytes);
        let mut output = Vec::new();
        while let Some((end, delimiter)) = find_sse_boundary(&self.buffer) {
            let event = self.buffer.split_to(end + delimiter);
            output.extend(self.absorb(&event[..end]));
        }
        output
    }

    fn finish(&mut self) -> Vec<Bytes> {
        let mut output = Vec::new();
        if !self.buffer.is_empty() {
            let event = self.buffer.split().freeze();
            output.extend(self.absorb(&event));
        }
        if !self.terminal {
            output.push(anthropic_event(
                "error",
                json!({"type":"error","error":{"type":"api_error","message":"Codex response ended before completion"}}),
            ));
            self.terminal = true;
        }
        output
    }

    fn absorb(&mut self, event: &[u8]) -> Vec<Bytes> {
        let Some(data) = sse_data(event) else {
            return Vec::new();
        };
        if data == "[DONE]" {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            return Vec::new();
        };
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        let mut output = Vec::new();

        if event_type == "response.created" {
            if let Some(response) = value.get("response") {
                output.push(self.start_message(response));
            }
            return output;
        }
        if self.terminal {
            return output;
        }
        if self.message_started == false {
            output.push(self.start_message(value.get("response").unwrap_or(&Value::Null)));
        }

        match event_type {
            "response.output_item.added" => {
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(item) = value.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool_unknown");
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let index = self.open_block(
                            json!({
                                "type":"tool_use", "id":call_id, "name":name, "input":{}
                            }),
                            &mut output,
                        );
                        self.tool_blocks.insert(output_index, (index, false));
                        self.used_tool = true;
                    }
                }
            }
            "response.content_part.added" => {
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let content_index = value
                    .get("content_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let part = value.get("part").unwrap_or(&Value::Null);
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("output_text" | "refusal")
                ) {
                    let block_index =
                        self.open_block(json!({"type":"text","text":""}), &mut output);
                    self.text_blocks
                        .insert((output_index, content_index), block_index);
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let content_index = value
                    .get("content_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let block_index =
                    if let Some(index) = self.text_blocks.get(&(output_index, content_index)) {
                        *index
                    } else {
                        let index = self.open_block(json!({"type":"text","text":""}), &mut output);
                        self.text_blocks
                            .insert((output_index, content_index), index);
                        index
                    };
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    output.push(anthropic_event(
                        "content_block_delta",
                        json!({
                            "type":"content_block_delta", "index":block_index,
                            "delta":{"type":"text_delta","text":delta}
                        }),
                    ));
                }
            }
            "response.content_part.done" => {
                let key = (
                    value
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    value
                        .get("content_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                if let Some(index) = self.text_blocks.remove(&key) {
                    self.close_block(index, &mut output);
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some((block_index, saw_delta)) = self.tool_blocks.get_mut(&output_index) {
                    if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                        output.push(anthropic_event(
                            "content_block_delta",
                            json!({
                                "type":"content_block_delta", "index":*block_index,
                                "delta":{"type":"input_json_delta","partial_json":delta}
                            }),
                        ));
                        *saw_delta = true;
                    }
                }
            }
            "response.function_call_arguments.done" => {}
            "response.output_item.done" => {
                let output_index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(item) = value.get("item") {
                    let unfinished_tool = item.get("type").and_then(Value::as_str)
                        == Some("function_call")
                        && matches!(
                            item.get("status").and_then(Value::as_str),
                            Some("incomplete" | "in_progress")
                        );
                    if !unfinished_tool {
                        if let Some((block_index, saw_delta)) =
                            self.tool_blocks.get_mut(&output_index)
                        {
                            if !*saw_delta {
                                if let Some(arguments) =
                                    item.get("arguments").and_then(Value::as_str)
                                {
                                    output.push(anthropic_event(
                                        "content_block_delta",
                                        json!({
                                            "type":"content_block_delta", "index":*block_index,
                                            "delta":{"type":"input_json_delta","partial_json":arguments}
                                        }),
                                    ));
                                }
                                *saw_delta = true;
                            }
                        }
                        self.close_output_blocks(output_index, &mut output);
                    }
                }
            }
            "response.completed" => {
                let response = value.get("response").unwrap_or(&Value::Null);
                output.extend(self.complete(response, false));
            }
            "response.incomplete" => {
                let response = value.get("response").unwrap_or(&Value::Null);
                output.extend(self.complete(response, true));
            }
            "response.failed" | "error" => {
                let message = value
                    .pointer("/response/error/message")
                    .or_else(|| value.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Codex response failed");
                output.push(anthropic_event(
                    "error",
                    json!({
                        "type":"error", "error":{"type":"api_error","message":message}
                    }),
                ));
                self.terminal = true;
            }
            _ => {}
        }
        output
    }

    fn start_message(&mut self, response: &Value) -> Bytes {
        if self.message_started {
            return Bytes::new();
        }
        self.message_started = true;
        self.message_id = response
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "msg_codex".to_string());
        self.model = response
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| self.fallback_model.clone());
        self.input_tokens = response
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        anthropic_event(
            "message_start",
            json!({
                "type":"message_start",
                "message":{
                    "id":self.message_id,
                    "type":"message",
                    "role":"assistant",
                    "model":self.model,
                    "content":[],
                    "stop_reason":null,
                    "stop_sequence":null,
                    "usage":{"input_tokens":self.input_tokens,"output_tokens":0}
                }
            }),
        )
    }

    fn open_block(&mut self, block: Value, output: &mut Vec<Bytes>) -> u64 {
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.open_blocks.insert(index);
        output.push(anthropic_event(
            "content_block_start",
            json!({
                "type":"content_block_start", "index":index, "content_block":block
            }),
        ));
        index
    }

    fn close_block(&mut self, index: u64, output: &mut Vec<Bytes>) {
        if self.open_blocks.remove(&index) {
            output.push(anthropic_event(
                "content_block_stop",
                json!({
                    "type":"content_block_stop", "index":index
                }),
            ));
        }
    }

    fn close_output_blocks(&mut self, output_index: u64, output: &mut Vec<Bytes>) {
        let text_keys = self
            .text_blocks
            .keys()
            .filter(|(candidate, _)| *candidate == output_index)
            .copied()
            .collect::<Vec<_>>();
        for key in text_keys {
            if let Some(index) = self.text_blocks.remove(&key) {
                self.close_block(index, output);
            }
        }
        if let Some((index, _)) = self.tool_blocks.remove(&output_index) {
            self.close_block(index, output);
        }
    }

    fn complete(&mut self, response: &Value, incomplete: bool) -> Vec<Bytes> {
        let mut output = Vec::new();
        if incomplete && !self.tool_blocks.is_empty() {
            output.push(anthropic_event(
                "error",
                json!({
                    "type":"error",
                    "error":{
                        "type":"api_error",
                        "message":"Codex stopped before completing a tool call; the partial tool was not sent to Claude Code"
                    }
                }),
            ));
            self.terminal = true;
            return output;
        }
        let open = self.open_blocks.iter().copied().collect::<Vec<_>>();
        for index in open {
            self.close_block(index, &mut output);
        }
        self.text_blocks.clear();
        self.tool_blocks.clear();
        let usage = response.get("usage").cloned().unwrap_or_else(|| json!({}));
        let output_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let stop_reason = if incomplete {
            "max_tokens"
        } else if self.used_tool || response_output_has_tool(response) {
            "tool_use"
        } else {
            "end_turn"
        };
        output.push(anthropic_event(
            "message_delta",
            json!({
                "type":"message_delta",
                "delta":{"stop_reason":stop_reason,"stop_sequence":null},
                "usage":{"output_tokens":output_tokens}
            }),
        ));
        output.push(anthropic_event(
            "message_stop",
            json!({"type":"message_stop"}),
        ));
        self.terminal = true;
        output
    }
}

fn response_output_has_tool(response: &Value) -> bool {
    response
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
}

fn anthropic_event(event_type: &str, data: Value) -> Bytes {
    let json = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
    Bytes::from(format!("event: {event_type}\ndata: {json}\n\n"))
}

fn sse_data(event: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(event).ok()?;
    let mut data = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    (!data.is_empty()).then(|| data.join("\n"))
}

fn find_sse_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let crlf = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| (index, 4));
    let lf = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| (index, 2));
    match (crlf, lf) {
        (Some(left), Some(right)) => Some(if left.0 <= right.0 { left } else { right }),
        (Some(boundary), None) | (None, Some(boundary)) => Some(boundary),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{codex_sse_stream, response_json_to_message, upstream_is_sse};
    use crate::source::ResponseMode;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use serde_json::{json, Value};

    #[test]
    fn claude_messages_modes_accept_sse_with_text_plain_content_type() {
        assert!(upstream_is_sse(
            ResponseMode::ClaudeMessagesSse,
            Some("text/plain; charset=utf-8")
        ));
        assert!(upstream_is_sse(
            ResponseMode::SseToClaudeMessagesJson,
            Some("text/plain; charset=utf-8")
        ));
    }

    #[test]
    fn other_modes_still_rely_on_the_sse_content_type() {
        assert!(upstream_is_sse(
            ResponseMode::SseToJson,
            Some("text/event-stream; charset=utf-8")
        ));
        assert!(!upstream_is_sse(
            ResponseMode::Passthrough,
            Some("application/json")
        ));
    }

    #[test]
    fn converts_responses_json_text_and_tools_to_anthropic_message() {
        let result = response_json_to_message(
            &json!({
                "id":"resp_1", "model":"gpt-6-luna", "status":"completed",
                "output":[
                    {"type":"message","content":[{"type":"output_text","text":"Done."}]},
                    {"type":"function_call","call_id":"tool_1","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"}
                ],
                "usage":{"input_tokens":12,"output_tokens":3}
            }),
            "fallback",
        );
        assert_eq!(result["type"], "message");
        assert_eq!(result["content"][0], json!({"type":"text","text":"Done."}));
        assert_eq!(result["content"][1]["type"], "tool_use");
        assert_eq!(result["content"][1]["input"]["cmd"], "pwd");
        assert_eq!(result["stop_reason"], "tool_use");
        assert_eq!(result["usage"]["input_tokens"], 12);
    }

    #[tokio::test]
    async fn streams_responses_text_and_tool_call_as_anthropic_events() {
        let source = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(Bytes::from_static(
                b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6-luna\"}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"tool_1\",\"name\":\"exec_command\",\"arguments\":\"\"}}\n\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"cmd\\\":\\\"pwd\\\"}\"}\n\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"tool_1\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"pwd\\\"}\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6-luna\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\"}],\"usage\":{\"output_tokens\":4}}}\n\n",
            )),
        ]);
        let mut output = Box::pin(codex_sse_stream(source, "fallback".to_string()));
        let mut text = String::new();
        while let Some(chunk) = output.next().await {
            text.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
        assert!(text.contains("event: message_start"));
        assert!(text.contains("\"type\":\"tool_use\""));
        assert!(text.contains("\"type\":\"input_json_delta\""));
        assert!(text.contains("\"stop_reason\":\"tool_use\""));
        assert!(text.contains("event: message_stop"));

        let event_json = text
            .split("\n\n")
            .filter_map(|event| event.lines().find_map(|line| line.strip_prefix("data: ")))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .collect::<Vec<_>>();
        assert!(event_json
            .iter()
            .any(|event| event["type"] == "content_block_stop"));
    }

    #[tokio::test]
    async fn incomplete_tool_stream_does_not_finalize_a_partial_tool() {
        let source = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6-luna\"}}\n\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"tool_1\",\"name\":\"exec_command\",\"arguments\":\"\"}}\n\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"cmd\\\":\"pwd\"}\"}\n\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_1\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
        ))]);
        let mut output = Box::pin(codex_sse_stream(source, "fallback".to_string()));
        let mut text = String::new();
        while let Some(chunk) = output.next().await {
            text.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
        assert!(text.contains("event: error"));
        assert!(text.contains("partial tool was not sent"));
        assert!(!text.contains("event: message_stop"));
        assert!(!text.contains("event: content_block_stop"));
    }
}
