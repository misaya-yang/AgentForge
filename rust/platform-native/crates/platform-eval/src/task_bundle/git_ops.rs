//! Git worktree lifecycle, strict patch application, diff capture, and bounded shell execution.

use super::redaction::redact_text;
use crate::Result;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Temporary detached git worktree that cleans up automatically on drop.
pub struct TempWorktree {
    repo_path: PathBuf,
    worktree_path: PathBuf,
    _temp_dir: tempfile::TempDir,
}

impl TempWorktree {
    pub fn create(repo_path: &Path, base_commit: &str) -> Result<Self> {
        if !repo_path.exists() {
            return Err(format!(
                "local git repository not found at '{}' (offline mode requires a local repo or --repo PATH)",
                repo_path.display()
            )
            .into());
        }
        let verify = Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args([
                "rev-parse",
                "--verify",
                &format!("{base_commit}^{{commit}}"),
            ])
            .output()?;
        if !verify.status.success() {
            let stderr = String::from_utf8_lossy(&verify.stderr);
            return Err(format!(
                "base_commit '{}' not found in repo '{}': {}",
                base_commit,
                repo_path.display(),
                stderr.trim()
            )
            .into());
        }

        let temp_dir = tempfile::tempdir()?;
        let worktree_path = temp_dir.path().join("worktree");
        let add = Command::new("git")
            .arg("-C")
            .arg(repo_path)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree_path)
            .arg(base_commit)
            .output()?;
        if !add.status.success() {
            let stderr = String::from_utf8_lossy(&add.stderr);
            return Err(format!(
                "failed to create git worktree at '{}': {}",
                base_commit,
                stderr.trim()
            )
            .into());
        }

        Ok(Self {
            repo_path: repo_path.to_path_buf(),
            worktree_path,
            _temp_dir: temp_dir,
        })
    }

    pub fn path(&self) -> &Path {
        &self.worktree_path
    }

    /// Strictly check and apply a unified git diff inside this worktree.
    pub fn apply_patch(&self, patch_text: &str) -> Result<()> {
        if patch_text.trim().is_empty() {
            return Ok(());
        }
        let patch_holder = tempfile::NamedTempFile::new()?;
        std::fs::write(patch_holder.path(), patch_text.as_bytes())?;

        let check = Command::new("git")
            .arg("-C")
            .arg(&self.worktree_path)
            .args(["apply", "--check"])
            .arg(patch_holder.path())
            .output()?;
        if !check.status.success() {
            let stderr = String::from_utf8_lossy(&check.stderr);
            return Err(format!("patch.diff failed git apply --check: {}", stderr.trim()).into());
        }

        let apply = Command::new("git")
            .arg("-C")
            .arg(&self.worktree_path)
            .args(["apply"])
            .arg(patch_holder.path())
            .output()?;
        if !apply.status.success() {
            let stderr = String::from_utf8_lossy(&apply.stderr);
            return Err(format!("patch.diff failed git apply: {}", stderr.trim()).into());
        }
        Ok(())
    }

    /// Capture all modified and newly created files in the worktree as a unified git diff.
    pub fn capture_diff(&self) -> Result<String> {
        let add_intent = Command::new("git")
            .arg("-C")
            .arg(&self.worktree_path)
            .args(["add", "-N", "."])
            .output()?;
        if !add_intent.status.success() {
            let stderr = String::from_utf8_lossy(&add_intent.stderr);
            return Err(format!("git add -N failed: {}", stderr.trim()).into());
        }
        let diff = Command::new("git")
            .arg("-C")
            .arg(&self.worktree_path)
            .args(["diff", "--no-ext-diff", "HEAD"])
            .output()?;
        if !diff.status.success() {
            let stderr = String::from_utf8_lossy(&diff.stderr);
            return Err(format!("git diff HEAD failed: {}", stderr.trim()).into());
        }
        Ok(String::from_utf8_lossy(&diff.stdout).into_owned())
    }
}

impl Drop for TempWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_path)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

/// Run a shell command via `sh -c` with a strict wall-clock timeout and scrubbed output.
pub async fn run_shell_command(
    command: &str,
    cwd: &Path,
    timeout_seconds: u64,
    extra_env: &BTreeMap<String, String>,
) -> Result<ShellOutput> {
    let start = Instant::now();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let child = cmd.spawn()?;
    let duration = Duration::from_secs(timeout_seconds.max(1));
    match tokio::time::timeout(duration, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(ShellOutput {
            exit_code: output.status.code().unwrap_or(-1),
            timed_out: false,
            duration_ms: start.elapsed().as_millis() as u64,
            stdout: redact_text(&String::from_utf8_lossy(&output.stdout)),
            stderr: redact_text(&String::from_utf8_lossy(&output.stderr)),
        }),
        Ok(Err(e)) => Err(format!("failed running command '{command}': {e}").into()),
        Err(_) => Ok(ShellOutput {
            exit_code: -1,
            timed_out: true,
            duration_ms: start.elapsed().as_millis() as u64,
            stdout: String::new(),
            stderr: format!("command timed out after {timeout_seconds}s"),
        }),
    }
}
