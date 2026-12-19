use super::*;
use ai_platform_provider_mock::WireProtocol;

#[tokio::test]
async fn offline_mock_matrix_passes_all_six_stages_across_all_protocols() {
    let targets = default_targets(None, None, "all").unwrap();
    let report = execute_matrix(MatrixMode::Mock, &targets, None, None)
        .await
        .unwrap();

    assert_eq!(report.result, "pass");
    assert!(report.offline);
    assert_eq!(report.total_tasks, 3);
    assert_eq!(report.passed_tasks, 3);
    assert_eq!(report.first_task_pass_rate, 1.0);
    assert!(report.failure_attribution_counts.is_empty());

    for task in &report.tasks {
        assert!(task.task_passed, "failed protocol {}", task.wire_protocol);
        assert!(task.capability_validated);
        assert_eq!(task.stages.len(), 6);
        let stage_names: Vec<&str> = task.stages.iter().map(|s| s.stage.as_str()).collect();
        assert_eq!(
            stage_names,
            vec![
                "streaming",
                "tool_calling",
                "context_compaction",
                "cancellation",
                "retry",
                "durable_recovery"
            ]
        );
        for stage in &task.stages {
            assert_eq!(stage.status, "pass", "stage {} failed", stage.stage);
            assert!(stage.model_id_propagated);
            assert!(stage.attribution.is_none());
        }
    }

    let summary = report.render_summary();
    assert!(summary.contains("100.0%"));
    assert!(summary.contains("responses_v1"));
    assert!(summary.contains("anthropic_messages"));
    assert!(summary.contains("chat_completions"));
}

#[tokio::test]
async fn record_and_offline_replay_roundtrip_scrubs_secrets_and_passes_matrix() {
    let dir = std::env::temp_dir().join(format!(
        "agentforge-matrix-cassette-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let targets = default_targets(None, None, "all").unwrap();

    let recorded = execute_matrix(MatrixMode::Record, &targets, Some(&dir), None)
        .await
        .unwrap();
    assert_eq!(recorded.result, "pass");
    assert_eq!(recorded.first_task_pass_rate, 1.0);

    for proto in ["chat_completions", "responses_v1", "anthropic_messages"] {
        let file_text = std::fs::read_to_string(dir.join(format!("{proto}.json"))).unwrap();
        assert!(!file_text.contains("sk-agentforge-offline-mock-key-0001"));
        assert!(file_text.contains("[REDACTED]"));
    }

    let replayed = execute_matrix(MatrixMode::Replay, &targets, Some(&dir), None)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(replayed.result, "pass");
    assert!(replayed.offline);
    assert_eq!(replayed.first_task_pass_rate, 1.0);
    assert_eq!(replayed.passed_tasks, 3);
}

#[tokio::test]
async fn failure_attribution_classifies_every_layer() {
    let target = vec![TaskTarget {
        provider_id: "dashscope".to_string(),
        model_id: "qwen3.7-plus".to_string(),
        protocol: WireProtocol::ResponsesV1,
    }];

    for layer in [
        AttributionLayer::Adapter,
        AttributionLayer::Protocol,
        AttributionLayer::Tool,
        AttributionLayer::Compaction,
        AttributionLayer::Cancel,
        AttributionLayer::Retry,
        AttributionLayer::Recovery,
    ] {
        let report = execute_matrix(MatrixMode::Mock, &target, None, Some(layer))
            .await
            .unwrap();
        assert_eq!(report.result, "fail", "layer {:?} should fail", layer);
        assert_eq!(report.first_task_pass_rate, 0.0);
        let first = report.tasks[0]
            .first_failure
            .as_ref()
            .expect("expected failure attribution");
        assert_eq!(first.layer, layer);
        assert_eq!(
            report
                .failure_attribution_counts
                .get(layer.as_str())
                .copied(),
            Some(1)
        );
    }
}
