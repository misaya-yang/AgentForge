use ai_platform_provider_mock::{
    Cassette, CassetteRecorder, CassetteReplayer, FaultKind, MockResponseSpec, MockServer,
    MockServerConfig, RecordConfig, RedactionError, ScenarioScript, ScrubConfig, ToolCallSpec,
    WireProtocol, scrub_cassette,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn sse_streaming_and_tool_call_deltas_across_all_three_protocols() {
    let protocols = [
        (WireProtocol::ChatCompletions, "/v1/chat/completions"),
        (WireProtocol::ResponsesV1, "/v1/responses"),
        (WireProtocol::AnthropicMessages, "/v1/messages"),
    ];

    for (proto, path) in protocols {
        let script = ScenarioScript::new()
            .push_response(
                MockResponseSpec::text("test-model-1", "Hello streaming world!")
                    .with_chunk_chars(6)
                    .with_usage(42, 18),
            )
            .push_response(
                MockResponseSpec::text("test-model-1", "")
                    .with_tool_calls(vec![ToolCallSpec {
                        id: "call_1".to_string(),
                        name: "lookup_weather".to_string(),
                        arguments_json: r#"{"city":"Shanghai","unit":"celsius"}"#.to_string(),
                    }])
                    .with_chunk_chars(8)
                    .with_usage(50, 22),
            );

        let server = MockServer::start(MockServerConfig::default(), script)
            .await
            .unwrap();
        let http = client();

        // Turn 1: text streaming
        let body = json!({
            "model": "test-model-1",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let resp = http
            .post(format!("{}{path}", server.base_url()))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/event-stream")
        );
        let sse = resp.text().await.unwrap();
        assert!(sse.contains("Hello "));
        assert!(sse.contains("stream"));
        assert!(sse.contains("rld!"));
        match proto {
            WireProtocol::ChatCompletions => {
                assert!(sse.contains("data: [DONE]"));
                assert!(sse.contains("\"prompt_tokens\":42"));
            }
            WireProtocol::ResponsesV1 => {
                assert!(sse.contains("event: response.created"));
                assert!(sse.contains("event: response.output_text.delta"));
                assert!(sse.contains("event: response.completed"));
                assert!(sse.contains("\"input_tokens\":42"));
            }
            WireProtocol::AnthropicMessages => {
                assert!(sse.contains("event: message_start"));
                assert!(sse.contains("event: content_block_delta"));
                assert!(sse.contains("event: message_stop"));
                assert!(sse.contains("\"output_tokens\":18"));
            }
            _ => unreachable!(),
        }

        // Turn 2: tool-call deltas
        let resp2 = http
            .post(format!("{}{path}", server.base_url()))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), 200);
        let sse2 = resp2.text().await.unwrap();
        assert!(sse2.contains("lookup_weather"));
        let mut assembled_args = String::new();
        for line in sse2.lines() {
            let Some(raw) = line.strip_prefix("data: ") else {
                continue;
            };
            if raw == "[DONE]" {
                continue;
            }
            let ev: Value = serde_json::from_str(raw).unwrap();
            match proto {
                WireProtocol::ChatCompletions => {
                    if let Some(arg) =
                        ev["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
                    {
                        assembled_args.push_str(arg);
                    }
                }
                WireProtocol::ResponsesV1 => {
                    if ev["type"] == "response.function_call_arguments.delta" {
                        if let Some(arg) = ev["delta"].as_str() {
                            assembled_args.push_str(arg);
                        }
                    }
                }
                WireProtocol::AnthropicMessages => {
                    if ev["type"] == "content_block_delta"
                        && ev["delta"]["type"] == "input_json_delta"
                    {
                        if let Some(arg) = ev["delta"]["partial_json"].as_str() {
                            assembled_args.push_str(arg);
                        }
                    }
                }
                _ => {}
            }
        }
        let parsed_args: Value = serde_json::from_str(&assembled_args).unwrap();
        assert_eq!(parsed_args["city"], "Shanghai");
        assert_eq!(parsed_args["unit"], "celsius");
    }
}

#[tokio::test]
async fn fault_injection_http_errors_and_mid_stream_disconnect() {
    let script = ScenarioScript::new()
        .push_fault(FaultKind::RateLimit429 {
            retry_after_secs: 2,
            message: "rate limited".into(),
        })
        .push_fault(FaultKind::InternalError500 {
            message: "boom 500".into(),
        })
        .push_fault(FaultKind::BadGateway502 {
            message: "boom 502".into(),
        })
        .push_fault(FaultKind::ServiceUnavailable503 {
            message: "boom 503".into(),
        })
        .push_fault(FaultKind::MidStreamDisconnect {
            chunks_before_drop: 2,
            chunk_delay_ms: 5,
        });

    let server = MockServer::start(MockServerConfig::default(), script)
        .await
        .unwrap();
    let http = client();
    let url = format!("{}/v1/chat/completions", server.base_url());
    let payload = json!({"model": "m1", "stream": true, "messages": []});

    let r429 = http.post(&url).json(&payload).send().await.unwrap();
    assert_eq!(r429.status(), 429);
    assert_eq!(r429.headers().get("retry-after").unwrap(), "2");

    let r500 = http.post(&url).json(&payload).send().await.unwrap();
    assert_eq!(r500.status(), 500);

    let r502 = http.post(&url).json(&payload).send().await.unwrap();
    assert_eq!(r502.status(), 502);

    let r503 = http.post(&url).json(&payload).send().await.unwrap();
    assert_eq!(r503.status(), 503);

    // Mid-stream disconnect: initial 200 headers arrive, then body stream errors before [DONE]
    let r_drop = http.post(&url).json(&payload).send().await.unwrap();
    assert_eq!(r_drop.status(), 200);
    let mut stream = r_drop.bytes_stream();
    let mut collected = String::new();
    let mut saw_error = false;
    while let Some(item) = stream.next().await {
        match item {
            Ok(bytes) => collected.push_str(&String::from_utf8_lossy(&bytes)),
            Err(_) => {
                saw_error = true;
                break;
            }
        }
    }
    assert!(saw_error, "expected stream error on mid-stream disconnect");
    assert!(!collected.contains("[DONE]"));
}

#[tokio::test]
async fn cancellation_hook_fires_across_protocols() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let long_text = "token ".repeat(60);
        let script = ScenarioScript::new().push_response(
            MockResponseSpec::text("cancel-model", long_text)
                .with_chunk_chars(6)
                .with_chunk_delay_ms(40),
        );
        let server = MockServer::start(MockServerConfig::default(), script)
            .await
            .unwrap();
        let http = client();
        let resp = http
            .post(format!("{}{path}", server.base_url()))
            .json(&json!({"model": "cancel-model", "stream": true, "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let mut stream = resp.bytes_stream();
        // Read first chunk then drop the stream to simulate client cancellation
        let first = stream.next().await.unwrap().unwrap();
        assert!(!first.is_empty());
        drop(stream);

        let cancel_ev = server
            .wait_for_cancel(Duration::from_secs(2))
            .await
            .expect("expected cancellation hook to fire");
        assert_eq!(cancel_ev.path, path);
        assert_eq!(cancel_ev.model.as_deref(), Some("cancel-model"));
        assert!(cancel_ev.chunks_sent_before_cancel >= 1);
    }
}

#[tokio::test]
async fn embeddings_and_rerank_endpoints_work() {
    let server = MockServer::start(MockServerConfig::default(), ScenarioScript::new())
        .await
        .unwrap();
    let http = client();

    let emb: Value = http
        .post(format!("{}/v1/embeddings", server.base_url()))
        .json(&json!({"model": "text-embed", "input": ["alpha", "beta"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(emb["data"].as_array().unwrap().len(), 2);
    assert_eq!(emb["data"][0]["embedding"].as_array().unwrap().len(), 8);

    let rerank: Value = http
        .post(format!("{}/v1/rerank", server.base_url()))
        .json(&json!({"query": "rust", "documents": ["doc1", "doc2", "doc3"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rerank["results"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn cassette_record_scrub_and_offline_replay_reproduces_exact_sse_and_usage() {
    let script = ScenarioScript::new().push_response(
        MockResponseSpec::text("qwen3.7-plus", "Cassette replay verified.")
            .with_chunk_chars(8)
            .with_usage(77, 19),
    );
    let mock = MockServer::start(
        MockServerConfig {
            required_bearer_token: Some("sk-live-secret-99999999".to_string()),
            ..Default::default()
        },
        script,
    )
    .await
    .unwrap();

    let scrub_cfg = ScrubConfig::default().with_literal_secret("tenant-secret-xyz");
    let recorder = CassetteRecorder::start(RecordConfig {
        upstream_base_url: mock.base_url(),
        provider_id: "dashscope".to_string(),
        model_id: "qwen3.7-plus".to_string(),
        wire_protocol: "responses_v1".to_string(),
        scrub: scrub_cfg.clone(),
    })
    .await
    .unwrap();

    let http = client();
    let recorded_sse = http
        .post(format!("{}/v1/responses", recorder.base_url()))
        .header("authorization", "Bearer sk-live-secret-99999999")
        .header("x-api-key", "sk-live-secret-99999999")
        .header("cookie", "sid=supersecret")
        .json(&json!({
            "model": "qwen3.7-plus",
            "stream": true,
            "input": "Echo tenant-secret-xyz safely"
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    let tmp_path = std::env::temp_dir().join(format!(
        "agentforge-cassette-test-{}.json",
        uuid::Uuid::new_v4().simple()
    ));
    let saved = recorder.save_sanitized(&tmp_path).unwrap();
    let disk_text = std::fs::read_to_string(&tmp_path).unwrap();
    assert!(!disk_text.contains("sk-live-secret-99999999"));
    assert!(!disk_text.contains("tenant-secret-xyz"));
    assert!(!disk_text.contains("supersecret"));
    assert!(disk_text.contains("[REDACTED]"));
    assert_eq!(saved.entries.len(), 1);

    // Drop mock & recorder to prove replay is 100% offline
    drop(recorder);
    drop(mock);

    let loaded = Cassette::load_verified(&tmp_path, &scrub_cfg).unwrap();
    let _ = std::fs::remove_file(&tmp_path);

    let replayer = CassetteReplayer::start(loaded, false).await.unwrap();
    let replayed_sse = http
        .post(format!("{}/v1/responses", replayer.base_url()))
        .json(&json!({"model": "qwen3.7-plus", "stream": true, "input": "replay"}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert_eq!(replayed_sse, recorded_sse);
    assert!(replayed_sse.contains("\"input_tokens\":77"));
    assert!(replayed_sse.contains("\"output_tokens\":19"));
    assert_eq!(replayer.replayed_count(), 1);
}

#[test]
fn fail_closed_scrubbing_rejects_unhandled_credential_headers() {
    let mut cassette = Cassette::new("openai", "gpt-5", "chat_completions");
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("x-custom-secret-token".to_string(), "raw-value".to_string());
    cassette
        .entries
        .push(ai_platform_provider_mock::CassetteEntry {
            sequence: 0,
            request: ai_platform_provider_mock::cassette::CassetteRequest {
                method: "POST".to_string(),
                path: "/v1/chat/completions".to_string(),
                headers,
                body: json!({"model": "gpt-5"}),
            },
            response: ai_platform_provider_mock::cassette::CassetteResponse {
                status: 200,
                headers: std::collections::BTreeMap::new(),
                is_sse: false,
                json_body: Some(json!({"ok": true})),
                sse_chunks: Vec::new(),
            },
        });

    let err = scrub_cassette(&cassette, &ScrubConfig::default()).unwrap_err();
    assert_eq!(
        err,
        RedactionError::UnhandledCredentialHeader("x-custom-secret-token".to_string())
    );
}
