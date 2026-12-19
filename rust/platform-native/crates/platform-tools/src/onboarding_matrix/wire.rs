//! Wire-protocol request builders, SSE parsers, canonical scripts, and capability checks.
use super::report::{AttributionLayer, FailureAttribution};
use ai_platform_gateway_foundation::capabilities;
use ai_platform_provider_mock::{
    FaultKind, MockResponseSpec, ScenarioScript, ToolCallSpec, WireProtocol,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Instant;

pub const COMPACT_MARKER: &str = "COMPACT-MARKER-77";
pub const RECOVERY_MARKER: &str = "RECOVERY-OK-99";
pub const MOCK_BEARER_KEY: &str = "sk-agentforge-offline-mock-key-0001";

#[derive(Default)]
pub struct ParsedSse {
    pub text: String,
    pub tool_name: Option<String>,
    pub tool_args: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub saw_terminal: bool,
    pub model_seen: Option<String>,
}

pub fn parse_sse_response(protocol: WireProtocol, raw: &str) -> Result<ParsedSse, String> {
    let mut parsed = ParsedSse::default();
    for line in raw.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            parsed.saw_terminal = true;
            continue;
        }
        let ev: Value =
            serde_json::from_str(data).map_err(|e| format!("invalid SSE JSON frame: {e}"))?;
        match protocol {
            WireProtocol::ChatCompletions => {
                if let Some(m) = ev["model"].as_str() {
                    parsed.model_seen = Some(m.to_string());
                }
                if let Some(delta) = ev["choices"][0]["delta"]["content"].as_str() {
                    parsed.text.push_str(delta);
                }
                if let Some(tc) = ev["choices"][0]["delta"]["tool_calls"]
                    .as_array()
                    .and_then(|a| a.first())
                {
                    if let Some(name) = tc["function"]["name"].as_str() {
                        parsed.tool_name = Some(name.to_string());
                    }
                    if let Some(args) = tc["function"]["arguments"].as_str() {
                        parsed.tool_args.push_str(args);
                    }
                }
                if let Some(u) = ev.get("usage").filter(|v| v.is_object()) {
                    parsed.input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0);
                    parsed.output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
                }
            }
            WireProtocol::ResponsesV1 => match ev["type"].as_str().unwrap_or("") {
                "response.created" => {
                    if let Some(m) = ev["response"]["model"].as_str() {
                        parsed.model_seen = Some(m.to_string());
                    }
                }
                "response.output_text.delta" => {
                    if let Some(d) = ev["delta"].as_str() {
                        parsed.text.push_str(d);
                    }
                }
                "response.output_item.added" => {
                    if ev["item"]["type"] == "function_call" {
                        if let Some(name) = ev["item"]["name"].as_str() {
                            parsed.tool_name = Some(name.to_string());
                        }
                    }
                }
                "response.function_call_arguments.delta" => {
                    if let Some(d) = ev["delta"].as_str() {
                        parsed.tool_args.push_str(d);
                    }
                }
                "response.completed" => {
                    parsed.saw_terminal = true;
                    if let Some(u) = ev["response"].get("usage").filter(|v| v.is_object()) {
                        parsed.input_tokens = u["input_tokens"].as_u64().unwrap_or(0);
                        parsed.output_tokens = u["output_tokens"].as_u64().unwrap_or(0);
                    }
                }
                _ => {}
            },
            WireProtocol::AnthropicMessages => match ev["type"].as_str().unwrap_or("") {
                "message_start" => {
                    if let Some(m) = ev["message"]["model"].as_str() {
                        parsed.model_seen = Some(m.to_string());
                    }
                    parsed.input_tokens =
                        ev["message"]["usage"]["input_tokens"].as_u64().unwrap_or(0);
                }
                "content_block_start" => {
                    if ev["content_block"]["type"] == "tool_use" {
                        if let Some(name) = ev["content_block"]["name"].as_str() {
                            parsed.tool_name = Some(name.to_string());
                        }
                    }
                }
                "content_block_delta" => match ev["delta"]["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = ev["delta"]["text"].as_str() {
                            parsed.text.push_str(t);
                        }
                    }
                    "input_json_delta" => {
                        if let Some(p) = ev["delta"]["partial_json"].as_str() {
                            parsed.tool_args.push_str(p);
                        }
                    }
                    _ => {}
                },
                "message_delta" => {
                    if let Some(out) = ev["usage"]["output_tokens"].as_u64() {
                        parsed.output_tokens = out;
                    }
                }
                "message_stop" => {
                    parsed.saw_terminal = true;
                }
                _ => {}
            },
            WireProtocol::Embeddings | WireProtocol::Rerank => {}
        }
    }
    Ok(parsed)
}

pub fn build_request_body(
    protocol: WireProtocol,
    model_id: &str,
    prompt: &str,
    with_tools: bool,
) -> Value {
    match protocol {
        WireProtocol::ChatCompletions => {
            let mut body = json!({
                "model": model_id,
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": [{"role": "user", "content": prompt}]
            });
            if with_tools {
                body["tools"] = json!([{
                    "type": "function",
                    "function": {
                        "name": "lookup_weather",
                        "description": "Lookup city weather",
                        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                    }
                }]);
            }
            body
        }
        WireProtocol::ResponsesV1 => {
            let mut body = json!({
                "model": model_id,
                "stream": true,
                "input": prompt
            });
            if with_tools {
                body["tools"] = json!([{
                    "type": "function",
                    "name": "lookup_weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }]);
            }
            body
        }
        WireProtocol::AnthropicMessages => {
            let mut body = json!({
                "model": model_id,
                "max_tokens": 512,
                "stream": true,
                "messages": [{"role": "user", "content": prompt}]
            });
            if with_tools {
                body["tools"] = json!([{
                    "name": "lookup_weather",
                    "description": "Lookup city weather",
                    "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
                }]);
            }
            body
        }
        WireProtocol::Embeddings | WireProtocol::Rerank => json!({"model": model_id}),
    }
}

pub fn build_canonical_script(
    model_id: &str,
    inject_failure: Option<AttributionLayer>,
) -> ScenarioScript {
    let stream_spec = if inject_failure == Some(AttributionLayer::Protocol) {
        MockResponseSpec::text(model_id, "Streaming output without usage").with_usage(0, 0)
    } else {
        MockResponseSpec::text(model_id, "Streaming onboarding verification complete.")
            .with_chunk_chars(10)
            .with_usage(40, 14)
    };

    let tool_turn1 = if inject_failure == Some(AttributionLayer::Tool) {
        MockResponseSpec::text(model_id, "Skipping tool call intentionally.").with_usage(36, 10)
    } else {
        MockResponseSpec::text(model_id, "")
            .with_tool_calls(vec![ToolCallSpec {
                id: "call_weather_1".to_string(),
                name: "lookup_weather".to_string(),
                arguments_json: r#"{"city":"Shanghai","unit":"celsius"}"#.to_string(),
            }])
            .with_chunk_chars(8)
            .with_usage(48, 20)
    };
    let tool_turn2 = MockResponseSpec::text(
        model_id,
        "Tool result confirmed: Shanghai is 22C and sunny.",
    )
    .with_usage(64, 18);

    let compact_summary = MockResponseSpec::text(
        model_id,
        format!("Compacted summary retaining {COMPACT_MARKER}."),
    )
    .with_usage(180, 24);
    let compact_recall = if inject_failure == Some(AttributionLayer::Compaction) {
        MockResponseSpec::text(model_id, "Summary recalled without marker.").with_usage(60, 12)
    } else {
        MockResponseSpec::text(model_id, format!("Recalled marker: {COMPACT_MARKER}."))
            .with_usage(52, 12)
    };

    let cancel_turn = if inject_failure == Some(AttributionLayer::Cancel) {
        MockResponseSpec::text(model_id, "Instant.")
            .with_chunk_chars(64)
            .with_chunk_delay_ms(0)
            .with_usage(20, 4)
    } else {
        MockResponseSpec::text(model_id, "long-cancel-segment ".repeat(40))
            .with_chunk_chars(10)
            .with_chunk_delay_ms(35)
            .with_usage(30, 80)
    };

    let retry_fault = FaultKind::RateLimit429 {
        retry_after_secs: 0,
        message: "injected transient 429".to_string(),
    };
    let retry_ok = MockResponseSpec::text(model_id, "Transient error recovered after retry.")
        .with_usage(44, 12);

    let recovery_turn = if inject_failure == Some(AttributionLayer::Recovery) {
        MockResponseSpec::text("wrong-drifted-model", "Recovered with wrong model.")
            .with_usage(42, 10)
    } else {
        MockResponseSpec::text(
            model_id,
            format!("Resumed session from checkpoint: {RECOVERY_MARKER} ({COMPACT_MARKER})."),
        )
        .with_usage(46, 16)
    };

    let mut script = ScenarioScript::new()
        .push_response(stream_spec)
        .push_response(tool_turn1)
        .push_response(tool_turn2)
        .push_response(compact_summary)
        .push_response(compact_recall)
        .push_response(cancel_turn)
        .push_fault(retry_fault);

    if inject_failure == Some(AttributionLayer::Retry) {
        script = script
            .push_fault(FaultKind::ServiceUnavailable503 {
                message: "injected persistent 503".to_string(),
            })
            .push_fault(FaultKind::ServiceUnavailable503 {
                message: "injected persistent 503".to_string(),
            });
    } else {
        script = script.push_response(retry_ok);
    }

    script.push_response(recovery_turn)
}

pub async fn send_sse_turn(
    http: &reqwest::Client,
    base_url: &str,
    protocol: WireProtocol,
    model_id: &str,
    prompt: &str,
    with_tools: bool,
) -> Result<(u16, String, f64), String> {
    let url = format!(
        "{}{}",
        base_url.trim_end_matches('/'),
        protocol.route_path()
    );
    let body = build_request_body(protocol, model_id, prompt, with_tools);
    let started = Instant::now();
    let mut req = http.post(&url).json(&body);
    match protocol {
        WireProtocol::AnthropicMessages => {
            req = req
                .header("x-api-key", MOCK_BEARER_KEY)
                .header("anthropic-version", "2023-06-01");
        }
        _ => {
            req = req.header("authorization", format!("Bearer {MOCK_BEARER_KEY}"));
        }
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("transport_error: {e}"))?;
    let status = resp.status().as_u16();
    let mut stream = resp.bytes_stream();
    let mut first_byte_ms = None;
    let mut collected = String::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("stream_read_error: {e}"))?;
        if first_byte_ms.is_none() && !bytes.is_empty() {
            first_byte_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
        }
        collected.push_str(&String::from_utf8_lossy(&bytes));
    }
    Ok((
        status,
        collected,
        first_byte_ms.unwrap_or_else(|| started.elapsed().as_secs_f64() * 1000.0),
    ))
}

pub fn validate_capability_profile(
    provider_id: &str,
    model_id: &str,
    protocol: WireProtocol,
    inject_failure: Option<AttributionLayer>,
) -> Result<Value, FailureAttribution> {
    if inject_failure == Some(AttributionLayer::Adapter) {
        return Err(FailureAttribution {
            layer: AttributionLayer::Adapter,
            code: "adapter.capability_mismatch".to_string(),
            stage: "streaming".to_string(),
            wire_protocol: protocol.as_str().to_string(),
            message: "injected adapter capability validation failure".to_string(),
        });
    }
    let catalog = capabilities::builtin(provider_id, model_id).unwrap_or_else(|| json!({}));
    let overrides = json!({
        "wire_protocols": {
            "preferred": protocol.as_str(),
            "supported": [protocol.as_str()]
        },
        "tools": {"function_calling": true},
        "streaming": {"text_deltas": true, "tool_call_deltas": true}
    });
    let effective =
        capabilities::effective(provider_id, model_id, &catalog, &overrides, true, false);
    capabilities::validate(effective).map_err(|_| FailureAttribution {
        layer: AttributionLayer::Adapter,
        code: "adapter.capability_profile_invalid".to_string(),
        stage: "streaming".to_string(),
        wire_protocol: protocol.as_str().to_string(),
        message: format!(
            "capability profile invalid for {provider_id}/{model_id} on {}",
            protocol.as_str()
        ),
    })
}
