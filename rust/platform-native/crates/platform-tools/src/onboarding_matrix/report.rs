//! Structured JSON receipt, first-task pass rate, and normalized failure attribution report.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MATRIX_REPORT_SCHEMA: &str = "agentforge-model-onboarding-matrix/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionLayer {
    Adapter,
    Protocol,
    Tool,
    Compaction,
    Cancel,
    Retry,
    Recovery,
}

impl AttributionLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Adapter => "adapter",
            Self::Protocol => "protocol",
            Self::Tool => "tool",
            Self::Compaction => "compaction",
            Self::Cancel => "cancel",
            Self::Retry => "retry",
            Self::Recovery => "recovery",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "adapter" => Some(Self::Adapter),
            "protocol" => Some(Self::Protocol),
            "tool" => Some(Self::Tool),
            "compaction" => Some(Self::Compaction),
            "cancel" | "cancellation" => Some(Self::Cancel),
            "retry" => Some(Self::Retry),
            "recovery" | "durable_recovery" => Some(Self::Recovery),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureAttribution {
    pub layer: AttributionLayer,
    pub code: String,
    pub stage: String,
    pub wire_protocol: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageOutcome {
    pub stage: String,
    pub status: String,
    pub elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model_id_propagated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<FailureAttribution>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolTaskReport {
    pub provider_id: String,
    pub model_id: String,
    pub wire_protocol: String,
    pub capability_validated: bool,
    pub task_passed: bool,
    pub total_elapsed_ms: f64,
    pub stages: Vec<StageOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_failure: Option<FailureAttribution>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixReport {
    pub schema: String,
    pub schema_version: u32,
    pub mode: String,
    pub result: String,
    pub offline: bool,
    pub first_task_pass_rate: f64,
    pub passed_tasks: usize,
    pub total_tasks: usize,
    pub failure_attribution_counts: BTreeMap<String, usize>,
    pub tasks: Vec<ProtocolTaskReport>,
}

impl MatrixReport {
    pub fn from_tasks(
        mode: impl Into<String>,
        offline: bool,
        tasks: Vec<ProtocolTaskReport>,
    ) -> Self {
        let total_tasks = tasks.len();
        let passed_tasks = tasks.iter().filter(|t| t.task_passed).count();
        let first_task_pass_rate = if total_tasks == 0 {
            0.0
        } else {
            passed_tasks as f64 / total_tasks as f64
        };
        let mut counts = BTreeMap::new();
        for task in &tasks {
            for stage in &task.stages {
                if let Some(attr) = &stage.attribution {
                    *counts.entry(attr.layer.as_str().to_string()).or_insert(0) += 1;
                }
            }
        }
        let result = if total_tasks > 0 && passed_tasks == total_tasks {
            "pass".to_string()
        } else {
            "fail".to_string()
        };
        Self {
            schema: MATRIX_REPORT_SCHEMA.to_string(),
            schema_version: 1,
            mode: mode.into(),
            result,
            offline,
            first_task_pass_rate,
            passed_tasks,
            total_tasks,
            failure_attribution_counts: counts,
            tasks,
        }
    }

    pub fn render_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# Model Onboarding Compatibility Matrix ({})\n\n",
            self.mode
        ));
        out.push_str(&format!(
            "- Result: **{}**\n- First-task pass rate: **{:.1}%** ({}/{})\n- Offline: `{}`\n\n",
            self.result.to_uppercase(),
            self.first_task_pass_rate * 100.0,
            self.passed_tasks,
            self.total_tasks,
            self.offline
        ));
        out.push_str("| Provider | Model | Protocol | Passed | Stages | First Failure |\n");
        out.push_str("| --- | --- | --- | --- | --- | --- |\n");
        for task in &self.tasks {
            let stages_ok = task.stages.iter().filter(|s| s.status == "pass").count();
            let fail_col = task
                .first_failure
                .as_ref()
                .map(|f| format!("`{}` ({})", f.code, f.layer.as_str()))
                .unwrap_or_else(|| "none".to_string());
            out.push_str(&format!(
                "| {} | {} | `{}` | {} | {}/{} | {} |\n",
                task.provider_id,
                task.model_id,
                task.wire_protocol,
                if task.task_passed { "PASS" } else { "FAIL" },
                stages_ok,
                task.stages.len(),
                fail_col
            ));
        }
        out
    }
}
