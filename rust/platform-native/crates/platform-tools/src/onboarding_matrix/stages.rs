//! Six-stage canonical onboarding task execution over mock or replayed providers.
use super::report::{AttributionLayer, FailureAttribution, ProtocolTaskReport, StageOutcome};
use super::wire::{
    COMPACT_MARKER, MOCK_BEARER_KEY, RECOVERY_MARKER, build_canonical_script, build_request_body,
    parse_sse_response, send_sse_turn, validate_capability_profile,
};
use ai_platform_provider_mock::{
    Cassette, CassetteRecorder, CassetteReplayer, MockServer, MockServerConfig, RecordConfig,
    ScrubConfig, WireProtocol,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixMode {
    Mock,
    Replay,
    Record,
}

impl MatrixMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mock => "mock",
            Self::Replay => "replay",
            Self::Record => "record",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mock" => Some(Self::Mock),
            "replay" => Some(Self::Replay),
            "record" => Some(Self::Record),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskTarget {
    pub provider_id: String,
    pub model_id: String,
    pub protocol: WireProtocol,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DurableCheckpoint {
    session_id: String,
    provider_id: String,
    model_id: String,
    wire_protocol: String,
    compacted_summary: String,
    last_turn_index: usize,
}

fn fail_stage(
    stage: &str,
    proto: WireProtocol,
    layer: AttributionLayer,
    code: &str,
    message: String,
    start: Instant,
    ttft_ms: Option<f64>,
) -> StageOutcome {
    StageOutcome {
        stage: stage.to_string(),
        status: "fail".to_string(),
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        ttft_ms,
        input_tokens: 0,
        output_tokens: 0,
        model_id_propagated: false,
        attribution: Some(FailureAttribution {
            layer,
            code: code.to_string(),
            stage: stage.to_string(),
            wire_protocol: proto.as_str().to_string(),
            message,
        }),
    }
}

pub async fn run_protocol_task(
    target: &TaskTarget,
    mode: MatrixMode,
    cassette_dir: Option<&Path>,
    inject_failure: Option<AttributionLayer>,
) -> Result<ProtocolTaskReport, String> {
    let task_start = Instant::now();
    let proto = target.protocol;
    let model = &target.model_id;

    let cap_result = validate_capability_profile(&target.provider_id, model, proto, inject_failure);
    let capability_validated = cap_result.is_ok();
    if let Err(attr) = cap_result {
        let stage = StageOutcome {
            stage: "streaming".to_string(),
            status: "fail".to_string(),
            elapsed_ms: task_start.elapsed().as_secs_f64() * 1000.0,
            ttft_ms: None,
            input_tokens: 0,
            output_tokens: 0,
            model_id_propagated: false,
            attribution: Some(attr.clone()),
        };
        return Ok(ProtocolTaskReport {
            provider_id: target.provider_id.clone(),
            model_id: model.clone(),
            wire_protocol: proto.as_str().to_string(),
            capability_validated: false,
            task_passed: false,
            total_elapsed_ms: task_start.elapsed().as_secs_f64() * 1000.0,
            stages: vec![stage],
            first_failure: Some(attr),
        });
    }

    let mut mock_guard: Option<MockServer> = None;
    let mut recorder_guard: Option<CassetteRecorder> = None;
    let mut replayer_guard: Option<CassetteReplayer> = None;

    let base_url = match mode {
        MatrixMode::Mock => {
            let server = MockServer::start(
                MockServerConfig {
                    default_model: model.clone(),
                    required_bearer_token: Some(MOCK_BEARER_KEY.to_string()),
                    ..Default::default()
                },
                build_canonical_script(model, inject_failure),
            )
            .await?;
            let url = server.base_url();
            mock_guard = Some(server);
            url
        }
        MatrixMode::Record => {
            let server = MockServer::start(
                MockServerConfig {
                    default_model: model.clone(),
                    required_bearer_token: Some(MOCK_BEARER_KEY.to_string()),
                    ..Default::default()
                },
                build_canonical_script(model, inject_failure),
            )
            .await?;
            let recorder = CassetteRecorder::start(RecordConfig {
                upstream_base_url: server.base_url(),
                provider_id: target.provider_id.clone(),
                model_id: model.clone(),
                wire_protocol: proto.as_str().to_string(),
                scrub: ScrubConfig::default().with_literal_secret(MOCK_BEARER_KEY),
            })
            .await?;
            let url = recorder.base_url();
            mock_guard = Some(server);
            recorder_guard = Some(recorder);
            url
        }
        MatrixMode::Replay => {
            let dir = cassette_dir.ok_or("replay mode requires --cassette-dir")?;
            let path = dir.join(format!("{}.json", proto.as_str()));
            let cassette = Cassette::load_verified(&path, &ScrubConfig::default())?;
            let replayer = CassetteReplayer::start(cassette, false).await?;
            let url = replayer.base_url();
            replayer_guard = Some(replayer);
            url
        }
    };

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http_client_failed: {e}"))?;

    let stages = vec![
        run_stage_streaming(&http, &base_url, proto, model).await,
        run_stage_tool_calling(&http, &base_url, proto, model).await,
        run_stage_compaction(&http, &base_url, proto, model).await,
        run_stage_cancellation(&http, &base_url, proto, model, mock_guard.as_ref(), mode).await,
        run_stage_retry(&http, &base_url, proto, model).await,
        run_stage_durable_recovery(&http, &base_url, &target.provider_id, proto, model).await,
    ];

    if mode == MatrixMode::Record {
        if let (Some(recorder), Some(dir)) = (recorder_guard.as_ref(), cassette_dir) {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let path = dir.join(format!("{}.json", proto.as_str()));
            recorder.save_sanitized(&path)?;
        }
    }

    drop(replayer_guard);
    drop(recorder_guard);
    drop(mock_guard);

    let first_failure = stages.iter().find_map(|s| s.attribution.clone());
    let task_passed = first_failure.is_none() && stages.iter().all(|s| s.status == "pass");

    Ok(ProtocolTaskReport {
        provider_id: target.provider_id.clone(),
        model_id: model.clone(),
        wire_protocol: proto.as_str().to_string(),
        capability_validated,
        task_passed,
        total_elapsed_ms: task_start.elapsed().as_secs_f64() * 1000.0,
        stages,
        first_failure,
    })
}

async fn run_stage_streaming(
    http: &reqwest::Client,
    base_url: &str,
    proto: WireProtocol,
    model: &str,
) -> StageOutcome {
    let start = Instant::now();
    match send_sse_turn(
        http,
        base_url,
        proto,
        model,
        "Verify deterministic streaming onboarding output.",
        false,
    )
    .await
    {
        Ok((200, raw, ttft)) => match parse_sse_response(proto, &raw) {
            Ok(parsed) => {
                let model_ok = parsed.model_seen.as_deref() == Some(model);
                let usage_ok = parsed.input_tokens > 0 && parsed.output_tokens > 0;
                let ok = parsed.saw_terminal && !parsed.text.is_empty() && usage_ok && model_ok;
                let attribution = if ok {
                    None
                } else if !usage_ok {
                    Some(FailureAttribution {
                        layer: AttributionLayer::Protocol,
                        code: "protocol.usage_missing".to_string(),
                        stage: "streaming".to_string(),
                        wire_protocol: proto.as_str().to_string(),
                        message: "terminal SSE usage accounting missing or zero".to_string(),
                    })
                } else if !model_ok {
                    Some(FailureAttribution {
                        layer: AttributionLayer::Adapter,
                        code: "adapter.model_propagation_mismatch".to_string(),
                        stage: "streaming".to_string(),
                        wire_protocol: proto.as_str().to_string(),
                        message: format!("expected model '{model}', saw {:?}", parsed.model_seen),
                    })
                } else {
                    Some(FailureAttribution {
                        layer: AttributionLayer::Protocol,
                        code: "protocol.sse_frame_invalid".to_string(),
                        stage: "streaming".to_string(),
                        wire_protocol: proto.as_str().to_string(),
                        message: "missing terminal SSE event or empty text".to_string(),
                    })
                };
                StageOutcome {
                    stage: "streaming".to_string(),
                    status: if ok { "pass" } else { "fail" }.to_string(),
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    ttft_ms: Some(ttft),
                    input_tokens: parsed.input_tokens,
                    output_tokens: parsed.output_tokens,
                    model_id_propagated: model_ok,
                    attribution,
                }
            }
            Err(err) => fail_stage(
                "streaming",
                proto,
                AttributionLayer::Protocol,
                "protocol.sse_parse_error",
                err,
                start,
                Some(ttft),
            ),
        },
        Ok((status, _, _)) => fail_stage(
            "streaming",
            proto,
            AttributionLayer::Protocol,
            "protocol.http_status_unexpected",
            format!("unexpected HTTP status {status}"),
            start,
            None,
        ),
        Err(err) => fail_stage(
            "streaming",
            proto,
            AttributionLayer::Protocol,
            "protocol.transport_error",
            err,
            start,
            None,
        ),
    }
}

async fn run_stage_tool_calling(
    http: &reqwest::Client,
    base_url: &str,
    proto: WireProtocol,
    model: &str,
) -> StageOutcome {
    let start = Instant::now();
    let Ok((200, raw1, ttft)) = send_sse_turn(
        http,
        base_url,
        proto,
        model,
        "Call lookup_weather for Shanghai in celsius.",
        true,
    )
    .await
    else {
        return fail_stage(
            "tool_calling",
            proto,
            AttributionLayer::Tool,
            "tool.turn1_failed",
            "tool invocation turn failed".to_string(),
            start,
            None,
        );
    };
    let parsed1 = match parse_sse_response(proto, &raw1) {
        Ok(p) => p,
        Err(err) => {
            return fail_stage(
                "tool_calling",
                proto,
                AttributionLayer::Tool,
                "tool.delta_parse_failed",
                err,
                start,
                Some(ttft),
            );
        }
    };
    let args_ok = parsed1.tool_name.as_deref() == Some("lookup_weather")
        && serde_json::from_str::<Value>(&parsed1.tool_args)
            .ok()
            .is_some_and(|v| v["city"] == "Shanghai");
    if !args_ok {
        return fail_stage(
            "tool_calling",
            proto,
            AttributionLayer::Tool,
            "tool.call_missing_or_invalid_args",
            format!(
                "expected lookup_weather(Shanghai), got {:?}({})",
                parsed1.tool_name, parsed1.tool_args
            ),
            start,
            Some(ttft),
        );
    }

    let turn2 = send_sse_turn(
        http,
        base_url,
        proto,
        model,
        r#"Tool lookup_weather result: {"city":"Shanghai","temp_c":22,"condition":"sunny"}"#,
        true,
    )
    .await;
    match turn2 {
        Ok((200, raw2, _)) => match parse_sse_response(proto, &raw2) {
            Ok(parsed2) if parsed2.saw_terminal && parsed2.text.contains("Shanghai") => {
                StageOutcome {
                    stage: "tool_calling".to_string(),
                    status: "pass".to_string(),
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    ttft_ms: Some(ttft),
                    input_tokens: parsed1.input_tokens + parsed2.input_tokens,
                    output_tokens: parsed1.output_tokens + parsed2.output_tokens,
                    model_id_propagated: parsed1.model_seen.as_deref() == Some(model)
                        && parsed2.model_seen.as_deref() == Some(model),
                    attribution: None,
                }
            }
            _ => fail_stage(
                "tool_calling",
                proto,
                AttributionLayer::Tool,
                "tool.execution_roundtrip_failed",
                "follow-up turn did not confirm tool result".to_string(),
                start,
                Some(ttft),
            ),
        },
        _ => fail_stage(
            "tool_calling",
            proto,
            AttributionLayer::Tool,
            "tool.followup_http_error",
            "tool follow-up turn failed".to_string(),
            start,
            Some(ttft),
        ),
    }
}

async fn run_stage_compaction(
    http: &reqwest::Client,
    base_url: &str,
    proto: WireProtocol,
    model: &str,
) -> StageOutcome {
    let start = Instant::now();
    let long_history = format!(
        "Compact this multi-turn context preserving {COMPACT_MARKER}: {}",
        "historical-context-entry ".repeat(80)
    );
    let Ok((200, raw_summary, ttft)) =
        send_sse_turn(http, base_url, proto, model, &long_history, false).await
    else {
        return fail_stage(
            "context_compaction",
            proto,
            AttributionLayer::Compaction,
            "compaction.summary_turn_failed",
            "compaction summary turn failed".to_string(),
            start,
            None,
        );
    };
    let parsed_summary = parse_sse_response(proto, &raw_summary).unwrap_or_default();

    let recall_prompt = format!(
        "Compacted summary: {}\nWhat marker was preserved?",
        parsed_summary.text
    );
    match send_sse_turn(http, base_url, proto, model, &recall_prompt, false).await {
        Ok((200, raw_recall, _)) => {
            let parsed_recall = parse_sse_response(proto, &raw_recall).unwrap_or_default();
            let preserved = parsed_recall.text.contains(COMPACT_MARKER);
            let model_ok = parsed_summary.model_seen.as_deref() == Some(model)
                && parsed_recall.model_seen.as_deref() == Some(model);
            StageOutcome {
                stage: "context_compaction".to_string(),
                status: if preserved && model_ok {
                    "pass"
                } else {
                    "fail"
                }
                .to_string(),
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                ttft_ms: Some(ttft),
                input_tokens: parsed_summary.input_tokens + parsed_recall.input_tokens,
                output_tokens: parsed_summary.output_tokens + parsed_recall.output_tokens,
                model_id_propagated: model_ok,
                attribution: if preserved && model_ok {
                    None
                } else {
                    Some(FailureAttribution {
                        layer: AttributionLayer::Compaction,
                        code: "compaction.marker_lost".to_string(),
                        stage: "context_compaction".to_string(),
                        wire_protocol: proto.as_str().to_string(),
                        message: format!("compacted recall turn lost marker {COMPACT_MARKER}"),
                    })
                },
            }
        }
        _ => fail_stage(
            "context_compaction",
            proto,
            AttributionLayer::Compaction,
            "compaction.recall_turn_failed",
            "post-compaction recall turn failed".to_string(),
            start,
            Some(ttft),
        ),
    }
}

async fn run_stage_cancellation(
    http: &reqwest::Client,
    base_url: &str,
    proto: WireProtocol,
    model: &str,
    mock: Option<&MockServer>,
    mode: MatrixMode,
) -> StageOutcome {
    let start = Instant::now();
    let url = format!("{}{}", base_url.trim_end_matches('/'), proto.route_path());
    let body = build_request_body(
        proto,
        model,
        "Generate a long stream that will be cancelled mid-flight.",
        false,
    );
    let mut req = http.post(&url).json(&body);
    match proto {
        WireProtocol::AnthropicMessages => {
            req = req
                .header("x-api-key", MOCK_BEARER_KEY)
                .header("anthropic-version", "2023-06-01");
        }
        _ => {
            req = req.header("authorization", format!("Bearer {MOCK_BEARER_KEY}"));
        }
    }
    let resp = match req.send().await {
        Ok(r) if r.status() == 200 => r,
        _ => {
            return fail_stage(
                "cancellation",
                proto,
                AttributionLayer::Cancel,
                "cancel.stream_start_failed",
                "failed to initiate cancellable stream".to_string(),
                start,
                None,
            );
        }
    };

    let mut stream = resp.bytes_stream();
    let first_chunk = stream.next().await;
    let ttft = start.elapsed().as_secs_f64() * 1000.0;
    let saw_first = matches!(first_chunk, Some(Ok(ref b)) if !b.is_empty());
    drop(stream);

    if mode == MatrixMode::Mock {
        let cancel_ev = match mock {
            Some(server) => server.wait_for_cancel(Duration::from_millis(800)).await,
            None => None,
        };
        let hook_ok = cancel_ev.as_ref().is_some_and(|ev| {
            ev.model.as_deref() == Some(model) && ev.chunks_sent_before_cancel >= 1
        });
        StageOutcome {
            stage: "cancellation".to_string(),
            status: if saw_first && hook_ok { "pass" } else { "fail" }.to_string(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            ttft_ms: Some(ttft),
            input_tokens: 0,
            output_tokens: 0,
            model_id_propagated: hook_ok,
            attribution: if saw_first && hook_ok {
                None
            } else {
                Some(FailureAttribution {
                    layer: AttributionLayer::Cancel,
                    code: "cancel.hook_not_observed".to_string(),
                    stage: "cancellation".to_string(),
                    wire_protocol: proto.as_str().to_string(),
                    message: "server cancellation hook did not fire before stream completion"
                        .to_string(),
                })
            },
        }
    } else {
        tokio::time::sleep(Duration::from_millis(25)).await;
        StageOutcome {
            stage: "cancellation".to_string(),
            status: if saw_first { "pass" } else { "fail" }.to_string(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            ttft_ms: Some(ttft),
            input_tokens: 0,
            output_tokens: 0,
            model_id_propagated: saw_first,
            attribution: if saw_first {
                None
            } else {
                Some(FailureAttribution {
                    layer: AttributionLayer::Cancel,
                    code: "cancel.stream_abort_failed".to_string(),
                    stage: "cancellation".to_string(),
                    wire_protocol: proto.as_str().to_string(),
                    message: "cancellable stream produced no initial chunk".to_string(),
                })
            },
        }
    }
}

async fn run_stage_retry(
    http: &reqwest::Client,
    base_url: &str,
    proto: WireProtocol,
    model: &str,
) -> StageOutcome {
    let start = Instant::now();
    let max_attempts = 3usize;
    let mut saw_transient = false;
    for attempt in 0..max_attempts {
        match send_sse_turn(
            http,
            base_url,
            proto,
            model,
            "Verify transient HTTP 429/503 retry recovery.",
            false,
        )
        .await
        {
            Ok((status, _, _)) if matches!(status, 429 | 500 | 502 | 503) => {
                saw_transient = true;
                tokio::time::sleep(Duration::from_millis(15 * (attempt as u64 + 1))).await;
            }
            Ok((200, raw, ttft)) => {
                let parsed = parse_sse_response(proto, &raw).unwrap_or_default();
                let ok = saw_transient && parsed.saw_terminal && !parsed.text.is_empty();
                return StageOutcome {
                    stage: "retry".to_string(),
                    status: if ok { "pass" } else { "fail" }.to_string(),
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    ttft_ms: Some(ttft),
                    input_tokens: parsed.input_tokens,
                    output_tokens: parsed.output_tokens,
                    model_id_propagated: parsed.model_seen.as_deref() == Some(model),
                    attribution: if ok {
                        None
                    } else {
                        Some(FailureAttribution {
                            layer: AttributionLayer::Retry,
                            code: "retry.transient_fault_not_observed".to_string(),
                            stage: "retry".to_string(),
                            wire_protocol: proto.as_str().to_string(),
                            message: "retry stage did not observe transient error before success"
                                .to_string(),
                        })
                    },
                };
            }
            _ => {}
        }
    }

    fail_stage(
        "retry",
        proto,
        AttributionLayer::Retry,
        "retry.budget_exhausted",
        format!("transient fault persisted across {max_attempts} retry attempts"),
        start,
        None,
    )
}

async fn run_stage_durable_recovery(
    http: &reqwest::Client,
    base_url: &str,
    provider_id: &str,
    proto: WireProtocol,
    model: &str,
) -> StageOutcome {
    let start = Instant::now();
    let checkpoint = DurableCheckpoint {
        session_id: format!("sess-{}", uuid::Uuid::new_v4().simple()),
        provider_id: provider_id.to_string(),
        model_id: model.to_string(),
        wire_protocol: proto.as_str().to_string(),
        compacted_summary: format!("Preserved {COMPACT_MARKER}"),
        last_turn_index: 5,
    };
    let checkpoint_path = std::env::temp_dir().join(format!(
        "agentforge-recovery-checkpoint-{}.json",
        uuid::Uuid::new_v4().simple()
    ));
    let persisted = serde_json::to_vec(&checkpoint)
        .ok()
        .and_then(|bytes| std::fs::write(&checkpoint_path, bytes).ok())
        .is_some();
    let reloaded = persisted
        .then(|| std::fs::read(&checkpoint_path).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<DurableCheckpoint>(&bytes).ok());
    let _ = std::fs::remove_file(&checkpoint_path);

    let Some(restored) = reloaded else {
        return fail_stage(
            "durable_recovery",
            proto,
            AttributionLayer::Recovery,
            "recovery.checkpoint_missing",
            "failed to persist or reload durable session checkpoint".to_string(),
            start,
            None,
        );
    };

    let resume_prompt = format!(
        "Resume session {} after restart with summary '{}' and reply {}.",
        restored.session_id, restored.compacted_summary, RECOVERY_MARKER
    );
    match send_sse_turn(
        http,
        base_url,
        proto,
        &restored.model_id,
        &resume_prompt,
        false,
    )
    .await
    {
        Ok((200, raw, ttft)) => {
            let parsed = parse_sse_response(proto, &raw).unwrap_or_default();
            let model_ok =
                parsed.model_seen.as_deref() == Some(model) && restored.model_id == model;
            let content_ok = parsed.saw_terminal
                && parsed.text.contains(RECOVERY_MARKER)
                && parsed.text.contains(COMPACT_MARKER);
            let ok = model_ok && content_ok;
            StageOutcome {
                stage: "durable_recovery".to_string(),
                status: if ok { "pass" } else { "fail" }.to_string(),
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                ttft_ms: Some(ttft),
                input_tokens: parsed.input_tokens,
                output_tokens: parsed.output_tokens,
                model_id_propagated: model_ok,
                attribution: if ok {
                    None
                } else if !model_ok {
                    Some(FailureAttribution {
                        layer: AttributionLayer::Recovery,
                        code: "recovery.model_id_drift".to_string(),
                        stage: "durable_recovery".to_string(),
                        wire_protocol: proto.as_str().to_string(),
                        message: format!(
                            "recovery turn drifted model_id: expected '{model}', got {:?}",
                            parsed.model_seen
                        ),
                    })
                } else {
                    Some(FailureAttribution {
                        layer: AttributionLayer::Recovery,
                        code: "recovery.context_not_restored".to_string(),
                        stage: "durable_recovery".to_string(),
                        wire_protocol: proto.as_str().to_string(),
                        message: "resumed turn did not confirm recovery and compacted context"
                            .to_string(),
                    })
                },
            }
        }
        _ => fail_stage(
            "durable_recovery",
            proto,
            AttributionLayer::Recovery,
            "recovery.resumed_turn_failed",
            "resumed turn failed after checkpoint reload".to_string(),
            start,
            None,
        ),
    }
}
