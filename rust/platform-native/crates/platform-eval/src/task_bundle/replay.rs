//! Deterministic mock replay and cross-model/cross-runner live replay for task bundles.

use super::{
    BundleFormat, Metadata, ReplayOrigin, TaskAssertion, VerificationReport,
    archive::load_and_verify_bundle,
    git_ops::{TempWorktree, run_shell_command},
    pack::{PackInput, pack_bundle},
    parse_events_jsonl,
    verify::run_verifier_commands,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineStep {
    pub index: usize,
    pub seq: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssertionOutcome {
    pub id: String,
    pub source: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockReplayReceipt {
    pub mode: String,
    pub offline: bool,
    pub source_bundle_digest: String,
    pub task_id: String,
    pub base_commit: String,
    pub runner_id: String,
    pub model_id: String,
    pub event_count: usize,
    pub counts_by_kind: BTreeMap<String, usize>,
    pub timeline: Vec<TimelineStep>,
    pub assertions: Vec<AssertionOutcome>,
    pub all_assertions_passed: bool,
    pub passed: bool,
}

fn evaluate_task_assertion(assertion: &TaskAssertion, events: &[Value]) -> AssertionOutcome {
    let matched = events.iter().any(|ev| {
        if let Some(expected_kind) = &assertion.kind {
            if ev.get("kind").and_then(Value::as_str) != Some(expected_kind.as_str()) {
                return false;
            }
        }
        if let Some(expected_name) = &assertion.name {
            if ev.get("name").and_then(Value::as_str) != Some(expected_name.as_str()) {
                return false;
            }
        }
        if let Some(expected_status) = &assertion.status {
            if ev.get("status").and_then(Value::as_str) != Some(expected_status.as_str()) {
                return false;
            }
        }
        if let Some(substr) = &assertion.payload_contains {
            let serialized = ev.to_string();
            if !serialized.contains(substr.as_str()) {
                return false;
            }
        }
        true
    });
    AssertionOutcome {
        id: assertion.id.clone(),
        source: "task.json".to_string(),
        passed: matched,
        detail: if matched {
            "matching event observed in deterministic timeline".to_string()
        } else {
            "no event matched assertion criteria".to_string()
        },
    }
}

/// Replay `events.jsonl` deterministically offline with zero network access.
pub fn replay_mock(bundle_path: &Path, out_receipt: Option<&Path>) -> Result<MockReplayReceipt> {
    let bundle = load_and_verify_bundle(bundle_path)?;
    let mut counts_by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut timeline = Vec::with_capacity(bundle.events.len());
    let mut assertions = Vec::new();

    for (index, event) in bundle.events.iter().enumerate() {
        let kind = event
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let seq = event
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or((index + 1) as u64);
        let name = event.get("name").and_then(Value::as_str).map(str::to_owned);
        let status = event
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);

        *counts_by_kind.entry(kind.clone()).or_insert(0) += 1;

        if kind == "assertion" {
            let passed = event
                .get("payload")
                .and_then(|p| p.get("passed"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| status.as_deref() == Some("pass"));
            let id = name
                .clone()
                .unwrap_or_else(|| format!("event_assertion_{}", index + 1));
            assertions.push(AssertionOutcome {
                id,
                source: "events.jsonl".to_string(),
                passed,
                detail: if passed {
                    "recorded event assertion passed".to_string()
                } else {
                    "recorded event assertion failed".to_string()
                },
            });
        }

        timeline.push(TimelineStep {
            index,
            seq,
            kind,
            name,
            status,
        });
    }

    for task_assertion in &bundle.task.assertions {
        assertions.push(evaluate_task_assertion(task_assertion, &bundle.events));
    }

    let all_assertions_passed = assertions.iter().all(|a| a.passed);
    let receipt = MockReplayReceipt {
        mode: "mock".to_string(),
        offline: true,
        source_bundle_digest: bundle.manifest.bundle_digest.clone(),
        task_id: bundle.task.task_id.clone(),
        base_commit: bundle.task.base_commit.clone(),
        runner_id: bundle.metadata.runner_id.clone(),
        model_id: bundle.metadata.model_id.clone(),
        event_count: bundle.events.len(),
        counts_by_kind,
        timeline,
        assertions,
        all_assertions_passed,
        passed: all_assertions_passed,
    };

    if let Some(out) = out_receipt {
        crate::write_report(out, &serde_json::to_value(&receipt)?)?;
    }
    Ok(receipt)
}

#[derive(Debug, Clone)]
pub struct LiveReplayOptions {
    pub bundle_path: PathBuf,
    pub runner_cmd: String,
    pub model_override: Option<String>,
    pub provider_override: Option<String>,
    pub runner_id_override: Option<String>,
    pub repo_override: Option<PathBuf>,
    pub out_bundle: PathBuf,
    pub format: BundleFormat,
    pub timeout_override: Option<u64>,
}

/// Re-execute `task.json` in a fresh worktree at `base_commit` with a swapped runner/model and pack a new bundle.
pub async fn replay_live(opts: &LiveReplayOptions) -> Result<(Value, bool)> {
    let start = Instant::now();
    let source = load_and_verify_bundle(&opts.bundle_path)?;

    let repo_path = opts
        .repo_override
        .clone()
        .unwrap_or_else(|| PathBuf::from(&source.task.repo));
    let worktree = TempWorktree::create(&repo_path, &source.task.base_commit)?;

    let scratch = tempfile::tempdir()?;
    let task_file_path = scratch.path().join("task.json");
    let events_out_path = scratch.path().join("events.jsonl");
    fs::write(
        &task_file_path,
        format!("{}\n", serde_json::to_string_pretty(&source.task)?),
    )?;

    let model_id = opts
        .model_override
        .clone()
        .unwrap_or_else(|| source.metadata.model_id.clone());
    let provider = opts
        .provider_override
        .clone()
        .unwrap_or_else(|| source.metadata.provider.clone());
    let runner_id = opts.runner_id_override.clone().unwrap_or_else(|| {
        opts.runner_cmd
            .split_whitespace()
            .next()
            .unwrap_or("custom-runner")
            .to_string()
    });

    let mut env = BTreeMap::new();
    env.insert(
        "TASK_BUNDLE_TASK_ID".to_string(),
        source.task.task_id.clone(),
    );
    env.insert("TASK_BUNDLE_PROMPT".to_string(), source.task.prompt.clone());
    env.insert(
        "TASK_BUNDLE_BASE_COMMIT".to_string(),
        source.task.base_commit.clone(),
    );
    env.insert(
        "TASK_BUNDLE_WORKTREE".to_string(),
        worktree.path().to_string_lossy().into_owned(),
    );
    env.insert(
        "TASK_BUNDLE_TASK_JSON".to_string(),
        task_file_path.to_string_lossy().into_owned(),
    );
    env.insert(
        "TASK_BUNDLE_EVENTS_OUT".to_string(),
        events_out_path.to_string_lossy().into_owned(),
    );
    env.insert("TASK_BUNDLE_MODEL".to_string(), model_id.clone());
    env.insert("TASK_BUNDLE_PROVIDER".to_string(), provider.clone());
    env.insert("TASK_BUNDLE_RUNNER_ID".to_string(), runner_id.clone());

    let cwd = match &source.task.working_dir {
        Some(rel) if !rel.trim().is_empty() => worktree.path().join(rel),
        _ => worktree.path().to_path_buf(),
    };
    let timeout = opts
        .timeout_override
        .unwrap_or(source.task.timeout_seconds)
        .max(1);

    let runner_output = run_shell_command(&opts.runner_cmd, &cwd, timeout, &env).await?;
    let patch_diff = worktree.capture_diff()?;

    let mut events = if events_out_path.is_file() {
        let raw = fs::read_to_string(&events_out_path)?;
        if raw.trim().is_empty() {
            vec![]
        } else {
            parse_events_jsonl(&raw)?
        }
    } else {
        vec![]
    };

    if events.is_empty() {
        events.push(json!({
            "seq": 1,
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "kind": "model",
            "name": runner_id,
            "status": if !runner_output.timed_out && runner_output.exit_code == 0 { "pass" } else { "fail" },
            "payload": {
                "model_id": model_id,
                "provider": provider,
                "exit_code": runner_output.exit_code,
                "timed_out": runner_output.timed_out,
                "duration_ms": runner_output.duration_ms,
                "stdout": runner_output.stdout,
                "stderr": runner_output.stderr
            }
        }));
    }

    let commands =
        run_verifier_commands(worktree.path(), &source.task, opts.timeout_override).await?;
    let all_commands_passed = !commands.is_empty() && commands.iter().all(|c| c.passed);
    let runner_ok = !runner_output.timed_out && runner_output.exit_code == 0;
    let passed = runner_ok && all_commands_passed;

    for cmd in &commands {
        let next_seq = (events.len() + 1) as u64;
        events.push(json!({
            "seq": next_seq,
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "kind": "verifier",
            "name": cmd.command,
            "status": if cmd.passed { "pass" } else { "fail" },
            "payload": {
                "exit_code": cmd.exit_code,
                "timed_out": cmd.timed_out,
                "duration_ms": cmd.duration_ms,
                "stdout": cmd.stdout,
                "stderr": cmd.stderr
            }
        }));
    }

    let verification = VerificationReport {
        status: if passed { "pass" } else { "fail" }.to_string(),
        offline: false,
        manifest_valid: true,
        patch_applied: true,
        base_commit: source.task.base_commit.clone(),
        verified_at: chrono::Utc::now().to_rfc3339(),
        duration_ms: start.elapsed().as_millis() as u64,
        error: if runner_ok {
            None
        } else {
            Some(format!(
                "runner exited with code {} (timed_out={})",
                runner_output.exit_code, runner_output.timed_out
            ))
        },
        commands,
    };

    let new_metadata = Metadata {
        runner_id: runner_id.clone(),
        model_id: model_id.clone(),
        provider: provider.clone(),
        sampling: source.metadata.sampling.clone(),
        tokens: source.metadata.tokens.clone(),
        replay_of: Some(ReplayOrigin {
            source_bundle_digest: source.manifest.bundle_digest.clone(),
            source_runner_id: source.metadata.runner_id.clone(),
            source_model_id: source.metadata.model_id.clone(),
            source_provider: source.metadata.provider.clone(),
        }),
        extra: source.metadata.extra.clone(),
    };

    let pack_result = pack_bundle(
        PackInput {
            task: serde_json::to_value(&source.task)?,
            events,
            patch: patch_diff,
            verification: Some(serde_json::to_value(&verification)?),
            metadata: serde_json::to_value(&new_metadata)?,
        },
        &opts.out_bundle,
        opts.format,
    )?;

    let summary = json!({
        "mode": "live",
        "passed": passed,
        "source_bundle_digest": source.manifest.bundle_digest,
        "output_bundle": opts.out_bundle.to_string_lossy(),
        "output_bundle_digest": pack_result.manifest.bundle_digest,
        "runner_id": runner_id,
        "model_id": model_id,
        "provider": provider,
        "runner_exit_code": runner_output.exit_code,
        "verification": verification,
        "manifest": pack_result.manifest
    });
    Ok((summary, passed))
}
