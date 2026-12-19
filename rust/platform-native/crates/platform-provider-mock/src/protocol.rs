//! Wire protocol definitions, deterministic JSON responses, and SSE chunk builders
//! matching `platform-gateway-foundation/src/capabilities.rs`.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    ChatCompletions,
    ResponsesV1,
    AnthropicMessages,
    Embeddings,
    Rerank,
}

impl WireProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::ResponsesV1 => "responses_v1",
            Self::AnthropicMessages => "anthropic_messages",
            Self::Embeddings => "embeddings",
            Self::Rerank => "rerank",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "chat_completions" => Some(Self::ChatCompletions),
            "responses_v1" => Some(Self::ResponsesV1),
            "anthropic_messages" => Some(Self::AnthropicMessages),
            "embeddings" => Some(Self::Embeddings),
            "rerank" => Some(Self::Rerank),
            _ => None,
        }
    }

    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            "/v1/chat/completions" => Some(Self::ChatCompletions),
            "/v1/responses" => Some(Self::ResponsesV1),
            "/v1/messages" => Some(Self::AnthropicMessages),
            "/v1/embeddings" => Some(Self::Embeddings),
            "/v1/rerank" => Some(Self::Rerank),
            _ => None,
        }
    }

    pub fn route_path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/v1/chat/completions",
            Self::ResponsesV1 => "/v1/responses",
            Self::AnthropicMessages => "/v1/messages",
            Self::Embeddings => "/v1/embeddings",
            Self::Rerank => "/v1/rerank",
        }
    }

    pub fn api_type(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic",
            _ => "openai",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallSpec {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct UsageSpec {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Default for UsageSpec {
    fn default() -> Self {
        Self {
            input_tokens: 32,
            output_tokens: 16,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockResponseSpec {
    pub model: String,
    pub text: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallSpec>,
    #[serde(default)]
    pub usage: UsageSpec,
    #[serde(default = "default_chunk_size")]
    pub chunk_chars: usize,
    #[serde(default)]
    pub chunk_delay_ms: u64,
}

fn default_chunk_size() -> usize {
    12
}

impl MockResponseSpec {
    pub fn text(model: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            text: text.into(),
            tool_calls: Vec::new(),
            usage: UsageSpec::default(),
            chunk_chars: default_chunk_size(),
            chunk_delay_ms: 0,
        }
    }

    pub fn with_tool_calls(mut self, tool_calls: Vec<ToolCallSpec>) -> Self {
        self.tool_calls = tool_calls;
        self
    }

    pub fn with_chunk_delay_ms(mut self, delay_ms: u64) -> Self {
        self.chunk_delay_ms = delay_ms;
        self
    }

    pub fn with_chunk_chars(mut self, chunk_chars: usize) -> Self {
        self.chunk_chars = chunk_chars.max(1);
        self
    }

    pub fn with_usage(mut self, input_tokens: u64, output_tokens: u64) -> Self {
        self.usage = UsageSpec {
            input_tokens,
            output_tokens,
        };
        self
    }
}

fn split_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let step = max_chars.max(1);
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(step)
        .map(|slice| slice.iter().collect())
        .collect()
}

pub fn build_chat_completion_json(spec: &MockResponseSpec, id: &str) -> Value {
    let total = spec.usage.input_tokens + spec.usage.output_tokens;
    let finish_reason = if spec.tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut message = json!({
        "role": "assistant",
        "content": if spec.text.is_empty() && !spec.tool_calls.is_empty() {
            Value::Null
        } else {
            Value::String(spec.text.clone())
        }
    });
    if !spec.tool_calls.is_empty() {
        message["tool_calls"] = json!(
            spec.tool_calls
                .iter()
                .map(|tc| json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments_json,
                    }
                }))
                .collect::<Vec<_>>()
        );
    }
    json!({
        "id": id,
        "object": "chat.completion",
        "created": 0,
        "model": spec.model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": spec.usage.input_tokens,
            "completion_tokens": spec.usage.output_tokens,
            "total_tokens": total
        }
    })
}

pub fn build_responses_json(spec: &MockResponseSpec, id: &str) -> Value {
    let total = spec.usage.input_tokens + spec.usage.output_tokens;
    let mut output = Vec::new();
    if !spec.text.is_empty() || spec.tool_calls.is_empty() {
        output.push(json!({
            "id": format!("msg_{id}"),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": spec.text,
                "annotations": []
            }]
        }));
    }
    for tc in &spec.tool_calls {
        output.push(json!({
            "id": format!("fc_{}", tc.id),
            "type": "function_call",
            "status": "completed",
            "call_id": tc.id,
            "name": tc.name,
            "arguments": tc.arguments_json
        }));
    }
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "model": spec.model,
        "output": output,
        "output_text": spec.text,
        "usage": {
            "input_tokens": spec.usage.input_tokens,
            "output_tokens": spec.usage.output_tokens,
            "total_tokens": total
        }
    })
}

pub fn build_messages_json(spec: &MockResponseSpec, id: &str) -> Value {
    let mut content = Vec::new();
    if !spec.text.is_empty() || spec.tool_calls.is_empty() {
        content.push(json!({
            "type": "text",
            "text": spec.text
        }));
    }
    for tc in &spec.tool_calls {
        let input: Value = serde_json::from_str(&tc.arguments_json).unwrap_or_else(|_| json!({}));
        content.push(json!({
            "type": "tool_use",
            "id": tc.id,
            "name": tc.name,
            "input": input
        }));
    }
    let stop_reason = if spec.tool_calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": spec.model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": spec.usage.input_tokens,
            "output_tokens": spec.usage.output_tokens
        }
    })
}

pub fn build_embeddings_json(
    inputs: &[&str],
    model: &str,
    dimensions: usize,
) -> Result<Value, String> {
    if !(1..=32).contains(&inputs.len()) {
        return Err("mock_embedding_batch_budget".into());
    }
    let data = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let hash = format!("{:x}", Sha256::digest(input.as_bytes()));
            let mut vector = (0..dimensions)
                .map(|i| {
                    let n =
                        u8::from_str_radix(&hash[2 * (i % 32)..2 * (i % 32) + 2], 16).unwrap_or(0);
                    (n as f64 - 127.5) / 128.0
                })
                .collect::<Vec<_>>();
            let norm = vector.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
            for n in &mut vector {
                *n /= norm;
            }
            json!({"index": index, "object": "embedding", "embedding": vector})
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "object": "list",
        "data": data,
        "model": model,
        "usage": {
            "prompt_tokens": 32 * inputs.len(),
            "total_tokens": 32 * inputs.len()
        }
    }))
}

pub fn build_rerank_json(doc_count: usize) -> Result<Value, String> {
    if !(1..=64).contains(&doc_count) {
        return Err("mock_rerank_budget".into());
    }
    Ok(json!({
        "id": "deterministic-rerank",
        "results": (0..doc_count)
            .map(|i| json!({"index": i, "relevance_score": 1.0 / (i + 1) as f64}))
            .collect::<Vec<_>>(),
        "usage": {"total_tokens": 32}
    }))
}

/// Build deterministic SSE frames (each string is one complete `event:/data:\n\n` frame).
pub fn build_sse_chunks(protocol: WireProtocol, spec: &MockResponseSpec, id: &str) -> Vec<String> {
    match protocol {
        WireProtocol::ChatCompletions => build_chat_sse(spec, id),
        WireProtocol::ResponsesV1 => build_responses_sse(spec, id),
        WireProtocol::AnthropicMessages => build_anthropic_sse(spec, id),
        WireProtocol::Embeddings | WireProtocol::Rerank => Vec::new(),
    }
}

fn sse_data(payload: &Value) -> String {
    format!("data: {}\n\n", serde_json::to_string(payload).unwrap())
}

fn sse_event(kind: &str, payload: &Value) -> String {
    format!(
        "event: {kind}\ndata: {}\n\n",
        serde_json::to_string(payload).unwrap()
    )
}

fn build_chat_sse(spec: &MockResponseSpec, id: &str) -> Vec<String> {
    let mut frames = Vec::new();
    frames.push(sse_data(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 0,
        "model": spec.model,
        "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": Value::Null}]
    })));
    for chunk in split_chunks(&spec.text, spec.chunk_chars) {
        frames.push(sse_data(&json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 0,
            "model": spec.model,
            "choices": [{"index": 0, "delta": {"content": chunk}, "finish_reason": Value::Null}]
        })));
    }
    for (idx, tc) in spec.tool_calls.iter().enumerate() {
        frames.push(sse_data(&json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 0,
            "model": spec.model,
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": idx,
                        "id": tc.id,
                        "type": "function",
                        "function": {"name": tc.name, "arguments": ""}
                    }]
                },
                "finish_reason": Value::Null
            }]
        })));
        for part in split_chunks(&tc.arguments_json, spec.chunk_chars) {
            frames.push(sse_data(&json!({
                "id": id,
                "object": "chat.completion.chunk",
                "created": 0,
                "model": spec.model,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": idx,
                            "function": {"arguments": part}
                        }]
                    },
                    "finish_reason": Value::Null
                }]
            })));
        }
    }
    let finish_reason = if spec.tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let total = spec.usage.input_tokens + spec.usage.output_tokens;
    frames.push(sse_data(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 0,
        "model": spec.model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}],
        "usage": {
            "prompt_tokens": spec.usage.input_tokens,
            "completion_tokens": spec.usage.output_tokens,
            "total_tokens": total
        }
    })));
    frames.push("data: [DONE]\n\n".to_string());
    frames
}

fn build_responses_sse(spec: &MockResponseSpec, id: &str) -> Vec<String> {
    let mut frames = Vec::new();
    let mut seq: i64 = 0;
    let mut next_seq = || {
        let current = seq;
        seq += 1;
        current
    };

    frames.push(sse_event(
        "response.created",
        &json!({
            "type": "response.created",
            "sequence_number": next_seq(),
            "response": {
                "id": id,
                "object": "response",
                "status": "in_progress",
                "model": spec.model
            }
        }),
    ));

    let mut output_index: usize = 0;
    if !spec.text.is_empty() || spec.tool_calls.is_empty() {
        let item_id = format!("msg_{id}");
        frames.push(sse_event(
            "response.output_item.added",
            &json!({
                "type": "response.output_item.added",
                "sequence_number": next_seq(),
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "message",
                    "status": "in_progress",
                    "role": "assistant",
                    "content": []
                }
            }),
        ));
        for delta in split_chunks(&spec.text, spec.chunk_chars) {
            frames.push(sse_event(
                "response.output_text.delta",
                &json!({
                    "type": "response.output_text.delta",
                    "sequence_number": next_seq(),
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "delta": delta
                }),
            ));
        }
        frames.push(sse_event(
            "response.output_text.done",
            &json!({
                "type": "response.output_text.done",
                "sequence_number": next_seq(),
                "item_id": item_id,
                "output_index": output_index,
                "content_index": 0,
                "text": spec.text
            }),
        ));
        frames.push(sse_event(
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "sequence_number": next_seq(),
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": spec.text, "annotations": []}]
                }
            }),
        ));
        output_index += 1;
    }

    for tc in &spec.tool_calls {
        let item_id = format!("fc_{}", tc.id);
        frames.push(sse_event(
            "response.output_item.added",
            &json!({
                "type": "response.output_item.added",
                "sequence_number": next_seq(),
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "function_call",
                    "status": "in_progress",
                    "call_id": tc.id,
                    "name": tc.name,
                    "arguments": ""
                }
            }),
        ));
        for delta in split_chunks(&tc.arguments_json, spec.chunk_chars) {
            frames.push(sse_event(
                "response.function_call_arguments.delta",
                &json!({
                    "type": "response.function_call_arguments.delta",
                    "sequence_number": next_seq(),
                    "item_id": item_id,
                    "output_index": output_index,
                    "delta": delta
                }),
            ));
        }
        frames.push(sse_event(
            "response.function_call_arguments.done",
            &json!({
                "type": "response.function_call_arguments.done",
                "sequence_number": next_seq(),
                "item_id": item_id,
                "output_index": output_index,
                "arguments": tc.arguments_json
            }),
        ));
        frames.push(sse_event(
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "sequence_number": next_seq(),
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "function_call",
                    "status": "completed",
                    "call_id": tc.id,
                    "name": tc.name,
                    "arguments": tc.arguments_json
                }
            }),
        ));
        output_index += 1;
    }

    let completed = build_responses_json(spec, id);
    frames.push(sse_event(
        "response.completed",
        &json!({
            "type": "response.completed",
            "sequence_number": next_seq(),
            "response": completed
        }),
    ));
    frames
}

fn build_anthropic_sse(spec: &MockResponseSpec, id: &str) -> Vec<String> {
    let mut frames = Vec::new();
    frames.push(sse_event(
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": spec.model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": {
                    "input_tokens": spec.usage.input_tokens,
                    "output_tokens": 0
                }
            }
        }),
    ));

    let mut block_index: usize = 0;
    if !spec.text.is_empty() || spec.tool_calls.is_empty() {
        frames.push(sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": block_index,
                "content_block": {"type": "text", "text": ""}
            }),
        ));
        for delta in split_chunks(&spec.text, spec.chunk_chars) {
            frames.push(sse_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": {"type": "text_delta", "text": delta}
                }),
            ));
        }
        frames.push(sse_event(
            "content_block_stop",
            &json!({
                "type": "content_block_stop",
                "index": block_index
            }),
        ));
        block_index += 1;
    }

    for tc in &spec.tool_calls {
        frames.push(sse_event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": block_index,
                "content_block": {
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": {}
                }
            }),
        ));
        for delta in split_chunks(&tc.arguments_json, spec.chunk_chars) {
            frames.push(sse_event(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": {"type": "input_json_delta", "partial_json": delta}
                }),
            ));
        }
        frames.push(sse_event(
            "content_block_stop",
            &json!({
                "type": "content_block_stop",
                "index": block_index
            }),
        ));
        block_index += 1;
    }

    let stop_reason = if spec.tool_calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    frames.push(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": Value::Null},
            "usage": {"output_tokens": spec.usage.output_tokens}
        }),
    ));
    frames.push(sse_event("message_stop", &json!({"type": "message_stop"})));
    frames
}
