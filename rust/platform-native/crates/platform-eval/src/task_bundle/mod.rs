//! Portable, content-addressed, replayable task bundles and offline CLI.

pub mod archive;
pub mod cli;
pub mod git_ops;
pub mod pack;
pub mod redaction;
pub mod replay;
pub mod verify;

#[cfg(test)]
mod tests;

use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const BUNDLE_SCHEMA_VERSION: &str = "agentforge/task-bundle/v1";
pub const BUNDLE_FORMAT_VERSION: &str = "1.0";

pub const MANIFEST_FILE: &str = "manifest.json";
pub const TASK_FILE: &str = "task.json";
pub const EVENTS_FILE: &str = "events.jsonl";
pub const PATCH_FILE: &str = "patch.diff";
pub const VERIFICATION_FILE: &str = "verification.json";
pub const METADATA_FILE: &str = "metadata.json";

/// The five content-addressed artifact files recorded in `manifest.json`.
pub const REQUIRED_ARTIFACTS: [&str; 5] = [
    EVENTS_FILE,
    METADATA_FILE,
    PATCH_FILE,
    TASK_FILE,
    VERIFICATION_FILE,
];

/// All six core files required in every task bundle.
pub const ALL_BUNDLE_FILES: [&str; 6] = [
    EVENTS_FILE,
    MANIFEST_FILE,
    METADATA_FILE,
    PATCH_FILE,
    TASK_FILE,
    VERIFICATION_FILE,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleFormat {
    Dir,
    Zip,
}

impl BundleFormat {
    pub fn from_output_path(path: &std::path::Path, explicit: Option<&str>) -> Result<Self> {
        match explicit {
            Some("dir") => Ok(Self::Dir),
            Some("zip") => Ok(Self::Zip),
            Some(other) => {
                Err(format!("unsupported bundle format '{other}'; expected dir or zip").into())
            }
            None => {
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                {
                    Ok(Self::Zip)
                } else {
                    Ok(Self::Dir)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDigest {
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: String,
    pub version: String,
    pub created_at: String,
    pub bundle_digest: String,
    pub files: BTreeMap<String, FileDigest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskAssertion {
    pub id: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub payload_contains: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSpec {
    pub task_id: String,
    pub repo: String,
    pub base_commit: String,
    pub prompt: String,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
    pub verifier_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<TaskAssertion>,
}

fn default_timeout_seconds() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayOrigin {
    pub source_bundle_digest: String,
    pub source_runner_id: String,
    pub source_model_id: String,
    pub source_provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub runner_id: String,
    pub model_id: String,
    pub provider: String,
    #[serde(default)]
    pub sampling: Map<String, Value>,
    #[serde(default)]
    pub tokens: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_of: Option<ReplayOrigin>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandVerification {
    pub command: String,
    pub exit_code: i32,
    pub passed: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReport {
    pub status: String,
    pub offline: bool,
    pub manifest_valid: bool,
    pub patch_applied: bool,
    pub base_commit: String,
    pub verified_at: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub commands: Vec<CommandVerification>,
}

/// Raw loaded and manifest-verified contents of a task bundle.
#[derive(Debug, Clone)]
pub struct LoadedBundle {
    pub manifest: Manifest,
    pub task: TaskSpec,
    pub events: Vec<Value>,
    pub patch: String,
    pub verification: Value,
    pub metadata: Metadata,
}

pub fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_valid_commit_sha(value: &str) -> bool {
    let trimmed = value.trim();
    (7..=40).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn validate_task(task: &TaskSpec) -> Result<()> {
    if task.task_id.trim().is_empty() {
        return Err("task.json requires a non-empty 'task_id'".into());
    }
    if task.repo.trim().is_empty() {
        return Err("task.json requires a non-empty 'repo'".into());
    }
    if !is_valid_commit_sha(&task.base_commit) {
        return Err(format!(
            "task.json 'base_commit' must be a 7-40 character hex SHA, got '{}'",
            task.base_commit
        )
        .into());
    }
    if task.prompt.trim().is_empty() {
        return Err("task.json requires a non-empty 'prompt'".into());
    }
    if task.timeout_seconds == 0 {
        return Err("task.json 'timeout_seconds' must be greater than zero".into());
    }
    if task.verifier_commands.is_empty()
        || task.verifier_commands.iter().any(|c| c.trim().is_empty())
    {
        return Err("task.json requires at least one non-empty verifier command".into());
    }
    if let Some(dir) = &task.working_dir {
        if dir.starts_with('/') || dir.contains('\\') || dir.split('/').any(|s| s == "..") {
            return Err(format!("task.json 'working_dir' is unsafe: '{dir}'").into());
        }
    }
    Ok(())
}

pub fn validate_metadata(metadata: &Metadata) -> Result<()> {
    if metadata.runner_id.trim().is_empty() {
        return Err("metadata.json requires a non-empty 'runner_id'".into());
    }
    if metadata.model_id.trim().is_empty() {
        return Err("metadata.json requires a non-empty 'model_id'".into());
    }
    if metadata.provider.trim().is_empty() {
        return Err("metadata.json requires a non-empty 'provider'".into());
    }
    Ok(())
}

pub fn parse_events_jsonl(raw: &str) -> Result<Vec<Value>> {
    let mut events = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| format!("events.jsonl line {} is not valid JSON: {e}", idx + 1))?;
        if !value.is_object() {
            return Err(format!("events.jsonl line {} must be a JSON object", idx + 1).into());
        }
        events.push(value);
    }
    Ok(events)
}

pub fn render_events_jsonl(events: &[Value]) -> Result<String> {
    let mut out = String::new();
    for event in events {
        out.push_str(&serde_json::to_string(event)?);
        out.push('\n');
    }
    Ok(out)
}
