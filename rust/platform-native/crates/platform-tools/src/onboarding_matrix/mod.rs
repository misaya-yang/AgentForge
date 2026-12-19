//! Single-task model onboarding compatibility matrix runner (`platform-tools model-onboarding-matrix`).
pub mod report;
pub mod stages;
#[cfg(test)]
mod tests;
pub mod wire;

use crate::{Args, Result, write_json};
use ai_platform_provider_mock::WireProtocol;
use report::{AttributionLayer, MatrixReport};
use serde_json::Value;
use stages::{MatrixMode, TaskTarget, run_protocol_task};
use std::path::{Path, PathBuf};

fn default_targets(
    provider_override: Option<&str>,
    model_override: Option<&str>,
    protocol_arg: &str,
) -> Result<Vec<TaskTarget>> {
    if protocol_arg == "all" {
        return Ok(vec![
            TaskTarget {
                provider_id: provider_override.unwrap_or("openai").to_string(),
                model_id: model_override.unwrap_or("gpt-4o-mini").to_string(),
                protocol: WireProtocol::ChatCompletions,
            },
            TaskTarget {
                provider_id: provider_override.unwrap_or("dashscope").to_string(),
                model_id: model_override.unwrap_or("qwen3.7-plus").to_string(),
                protocol: WireProtocol::ResponsesV1,
            },
            TaskTarget {
                provider_id: provider_override.unwrap_or("anthropic").to_string(),
                model_id: model_override.unwrap_or("claude-sonnet-4-6").to_string(),
                protocol: WireProtocol::AnthropicMessages,
            },
        ]);
    }

    let protocol = WireProtocol::parse(protocol_arg).ok_or_else(|| {
        format!(
            "unsupported --protocol '{protocol_arg}'; expected chat_completions|responses_v1|anthropic_messages|all"
        )
    })?;
    let (default_provider, default_model) = match protocol {
        WireProtocol::ChatCompletions => ("openai", "gpt-4o-mini"),
        WireProtocol::ResponsesV1 => ("dashscope", "qwen3.7-plus"),
        WireProtocol::AnthropicMessages => ("anthropic", "claude-sonnet-4-6"),
        WireProtocol::Embeddings | WireProtocol::Rerank => {
            return Err("matrix six-stage runner requires a generation wire protocol".into());
        }
    };
    Ok(vec![TaskTarget {
        provider_id: provider_override.unwrap_or(default_provider).to_string(),
        model_id: model_override.unwrap_or(default_model).to_string(),
        protocol,
    }])
}

pub async fn execute_matrix(
    mode: MatrixMode,
    targets: &[TaskTarget],
    cassette_dir: Option<&Path>,
    inject_failure: Option<AttributionLayer>,
) -> Result<MatrixReport> {
    let mut reports = Vec::with_capacity(targets.len());
    for target in targets {
        let report = run_protocol_task(target, mode, cassette_dir, inject_failure)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        reports.push(report);
    }
    let offline = matches!(mode, MatrixMode::Mock | MatrixMode::Replay);
    Ok(MatrixReport::from_tasks(mode.as_str(), offline, reports))
}

pub fn run(args: &Args) -> Result<Value> {
    let mode_raw = args
        .values
        .get("--mode")
        .map(String::as_str)
        .unwrap_or("mock");
    let mode = MatrixMode::parse(mode_raw)
        .ok_or_else(|| format!("unsupported --mode '{mode_raw}'; expected mock|replay|record"))?;
    let protocol_arg = args
        .values
        .get("--protocol")
        .map(String::as_str)
        .unwrap_or("all");
    let provider = args.values.get("--provider").map(String::as_str);
    let model = args.values.get("--model").map(String::as_str);
    let cassette_dir = args.values.get("--cassette-dir").map(PathBuf::from);
    let inject_failure = match args.values.get("--inject-failure") {
        Some(raw) => Some(AttributionLayer::parse(raw).ok_or_else(|| {
            format!(
                "unsupported --inject-failure '{raw}'; expected adapter|protocol|tool|compaction|cancel|retry|recovery"
            )
        })?),
        None => None,
    };

    let targets = default_targets(provider, model, protocol_arg)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let report = rt.block_on(execute_matrix(
        mode,
        &targets,
        cassette_dir.as_deref(),
        inject_failure,
    ))?;

    let value = serde_json::to_value(&report)?;
    if let Some(out_path) = args.values.get("--output") {
        write_json(Path::new(out_path), &value)?;
    }
    if let Some(summary_path) = args.values.get("--summary-out") {
        let p = Path::new(summary_path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, report.render_summary())?;
    }

    Ok(value)
}
