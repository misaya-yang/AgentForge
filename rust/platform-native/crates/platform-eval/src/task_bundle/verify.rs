//! Offline verification of a portable task bundle in a clean temporary git worktree.

use super::{
    CommandVerification, TaskSpec, VerificationReport,
    archive::load_and_verify_bundle,
    git_ops::{TempWorktree, run_shell_command},
};
use crate::Result;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub bundle_path: PathBuf,
    pub repo_override: Option<PathBuf>,
    pub out_verification: Option<PathBuf>,
    pub timeout_override: Option<u64>,
}

/// Run the pinned verifier commands from `task` inside `worktree_root` completely offline.
pub async fn run_verifier_commands(
    worktree_root: &Path,
    task: &TaskSpec,
    timeout_override: Option<u64>,
) -> Result<Vec<CommandVerification>> {
    let cwd = match &task.working_dir {
        Some(rel) if !rel.trim().is_empty() => worktree_root.join(rel),
        _ => worktree_root.to_path_buf(),
    };
    let timeout = timeout_override.unwrap_or(task.timeout_seconds).max(1);
    let empty_env = BTreeMap::new();
    let mut results = Vec::with_capacity(task.verifier_commands.len());

    for command in &task.verifier_commands {
        let output = run_shell_command(command, &cwd, timeout, &empty_env).await?;
        let passed = !output.timed_out && output.exit_code == 0;
        results.push(CommandVerification {
            command: command.clone(),
            exit_code: output.exit_code,
            passed,
            timed_out: output.timed_out,
            duration_ms: output.duration_ms,
            stdout: output.stdout,
            stderr: output.stderr,
        });
    }
    Ok(results)
}

/// Verify manifest digests, checkout `base_commit`, apply `patch.diff`, and run verifiers offline.
pub async fn verify_bundle(opts: &VerifyOptions) -> Result<VerificationReport> {
    let start = Instant::now();
    let bundle = load_and_verify_bundle(&opts.bundle_path)?;

    let repo_path = opts
        .repo_override
        .clone()
        .unwrap_or_else(|| PathBuf::from(&bundle.task.repo));
    let worktree = TempWorktree::create(&repo_path, &bundle.task.base_commit)?;

    if let Err(err) = worktree.apply_patch(&bundle.patch) {
        let report = VerificationReport {
            status: "fail".to_string(),
            offline: true,
            manifest_valid: true,
            patch_applied: false,
            base_commit: bundle.task.base_commit.clone(),
            verified_at: chrono::Utc::now().to_rfc3339(),
            duration_ms: start.elapsed().as_millis() as u64,
            error: Some(err.to_string()),
            commands: vec![],
        };
        if let Some(out) = &opts.out_verification {
            crate::write_report(out, &serde_json::to_value(&report)?)?;
        }
        return Ok(report);
    }

    let commands =
        run_verifier_commands(worktree.path(), &bundle.task, opts.timeout_override).await?;
    let all_passed = !commands.is_empty() && commands.iter().all(|c| c.passed);
    let report = VerificationReport {
        status: if all_passed { "pass" } else { "fail" }.to_string(),
        offline: true,
        manifest_valid: true,
        patch_applied: true,
        base_commit: bundle.task.base_commit.clone(),
        verified_at: chrono::Utc::now().to_rfc3339(),
        duration_ms: start.elapsed().as_millis() as u64,
        error: None,
        commands,
    };

    if let Some(out) = &opts.out_verification {
        crate::write_report(out, &serde_json::to_value(&report)?)?;
    }
    Ok(report)
}
