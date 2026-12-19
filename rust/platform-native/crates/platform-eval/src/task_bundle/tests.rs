use super::{
    ALL_BUNDLE_FILES, BundleFormat, EVENTS_FILE, MANIFEST_FILE, METADATA_FILE, PATCH_FILE,
    TASK_FILE, VERIFICATION_FILE,
    archive::load_and_verify_bundle,
    cli::run as run_cli,
    pack::{PackInput, pack_bundle},
    replay::{LiveReplayOptions, replay_live, replay_mock},
    verify::{VerifyOptions, verify_bundle},
};
use crate::cli::Args;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

struct TestRepo {
    _dir: tempfile::TempDir,
    path: PathBuf,
    base_commit: String,
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn create_test_repo() -> TestRepo {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    fs::create_dir_all(&path).unwrap();
    git(&path, &["init"]);
    git(&path, &["config", "user.email", "test@example.com"]);
    git(&path, &["config", "user.name", "Test User"]);
    fs::write(path.join("answer.txt"), "wrong\n").unwrap();
    fs::write(
        path.join("check.sh"),
        "#!/bin/sh\ngrep -qx 'correct' answer.txt\n",
    )
    .unwrap();
    git(&path, &["add", "."]);
    git(&path, &["commit", "-m", "initial commit"]);
    let base_commit = git(&path, &["rev-parse", "HEAD"]);
    TestRepo {
        _dir: dir,
        path,
        base_commit,
    }
}

fn sample_patch() -> String {
    concat!(
        "diff --git a/answer.txt b/answer.txt\n",
        "--- a/answer.txt\n",
        "+++ b/answer.txt\n",
        "@@ -1 +1 @@\n",
        "-wrong\n",
        "+correct\n",
    )
    .to_string()
}

fn sample_input(repo: &TestRepo, verifier_cmd: &str) -> PackInput {
    PackInput {
        task: json!({
            "task_id": "fix-answer-001",
            "repo": repo.path.to_string_lossy(),
            "base_commit": repo.base_commit,
            "prompt": "Update answer.txt from wrong to correct.",
            "timeout_seconds": 30,
            "verifier_commands": [verifier_cmd],
            "assertions": [
                {
                    "id": "verifier-passed",
                    "kind": "verifier",
                    "status": "pass"
                }
            ]
        }),
        events: vec![
            json!({"seq": 1, "kind": "model", "name": "plan", "status": "pass", "payload": {"text": "edit answer.txt"}}),
            json!({"seq": 2, "kind": "tool", "name": "apply_patch", "status": "pass", "payload": {"file": "answer.txt"}}),
            json!({"seq": 3, "kind": "verifier", "name": verifier_cmd, "status": "pass", "payload": {"exit_code": 0}}),
            json!({"seq": 4, "kind": "assertion", "name": "answer_updated", "status": "pass", "payload": {"passed": true}}),
        ],
        patch: sample_patch(),
        verification: None,
        metadata: json!({
            "runner_id": "agentforge-native",
            "model_id": "model-alpha",
            "provider": "openai",
            "sampling": {"temperature": 0.0, "max_tokens": 1024},
            "tokens": {"input_tokens": 120, "output_tokens": 45, "total_tokens": 165}
        }),
    }
}

#[tokio::test]
async fn pack_and_verify_dir_and_zip_offline() {
    let repo = create_test_repo();
    let work = tempfile::tempdir().unwrap();
    let dir_bundle = work.path().join("bundle-dir");
    let zip_bundle = work.path().join("bundle.zip");

    let packed_dir = pack_bundle(
        sample_input(&repo, "sh check.sh"),
        &dir_bundle,
        BundleFormat::Dir,
    )
    .expect("pack dir");
    for file in ALL_BUNDLE_FILES {
        assert!(dir_bundle.join(file).is_file(), "missing {file}");
    }
    assert_eq!(packed_dir.manifest.files.len(), 5);

    let packed_zip = pack_bundle(
        sample_input(&repo, "sh check.sh"),
        &zip_bundle,
        BundleFormat::Zip,
    )
    .expect("pack zip");
    assert!(zip_bundle.is_file());
    assert_eq!(
        packed_dir.manifest.bundle_digest,
        packed_zip.manifest.bundle_digest
    );

    let out_ver = work.path().join("verification-out.json");
    let dir_report = verify_bundle(&VerifyOptions {
        bundle_path: dir_bundle.clone(),
        repo_override: None,
        out_verification: Some(out_ver.clone()),
        timeout_override: None,
    })
    .await
    .expect("verify dir");
    assert_eq!(dir_report.status, "pass");
    assert!(dir_report.manifest_valid);
    assert!(dir_report.patch_applied);
    assert_eq!(dir_report.commands.len(), 1);
    assert!(dir_report.commands[0].passed);
    assert!(out_ver.is_file());

    let zip_report = verify_bundle(&VerifyOptions {
        bundle_path: zip_bundle.clone(),
        repo_override: None,
        out_verification: None,
        timeout_override: None,
    })
    .await
    .expect("verify zip");
    assert_eq!(zip_report.status, "pass");

    // Original repo must remain clean and unchanged at base_commit.
    assert_eq!(
        fs::read_to_string(repo.path.join("answer.txt")).unwrap(),
        "wrong\n"
    );
    assert!(git(&repo.path, &["status", "--porcelain"]).is_empty());
}

#[test]
fn pack_scrubs_secrets_across_all_artifacts() {
    let repo = create_test_repo();
    let work = tempfile::tempdir().unwrap();
    let bundle_dir = work.path().join("scrubbed");

    let mut input = sample_input(&repo, "sh check.sh");
    input.task["prompt"] = json!(
        "Fetch https://alice:SuperSecretPass@example.com/repo with Authorization: Bearer tok_secret_123 and api_key=sk_live_999"
    );
    input.events.push(json!({
        "seq": 5,
        "kind": "tool",
        "name": "http_call",
        "status": "pass",
        "payload": {
            "authorization": "Bearer nested_secret_abc",
            "x_api_key": "key_nested_456",
            "cookie": "session=xyz",
            "note": "password=my_secret_pw cookie=sid_123"
        }
    }));
    input.patch = format!(
        "{}# api_key=sk_patch_secret_777 https://bob:pw123@git.local/r\n",
        sample_patch()
    );
    input.metadata["extra"] = json!({
        "access_token": "tok_meta_888",
        "header": "Bearer meta_bearer_999"
    });

    pack_bundle(input, &bundle_dir, BundleFormat::Dir).expect("pack scrubbed");

    for file in [
        TASK_FILE,
        EVENTS_FILE,
        PATCH_FILE,
        METADATA_FILE,
        VERIFICATION_FILE,
    ] {
        let content = fs::read_to_string(bundle_dir.join(file)).unwrap();
        for leaked in [
            "SuperSecretPass",
            "tok_secret_123",
            "sk_live_999",
            "nested_secret_abc",
            "key_nested_456",
            "my_secret_pw",
            "sid_123",
            "sk_patch_secret_777",
            "pw123",
            "tok_meta_888",
            "meta_bearer_999",
        ] {
            assert!(
                !content.contains(leaked),
                "secret '{leaked}' leaked into {file}: {content}"
            );
        }
    }

    // Token counters must NOT be redacted.
    let loaded = load_and_verify_bundle(&bundle_dir).expect("load scrubbed");
    assert_eq!(loaded.metadata.tokens.input_tokens, 120);
    assert_eq!(loaded.metadata.tokens.output_tokens, 45);
    assert_eq!(loaded.metadata.tokens.total_tokens, 165);
}

#[tokio::test]
async fn verify_rejects_tampered_digest_missing_file_bad_patch_and_failing_test() {
    let repo = create_test_repo();
    let work = tempfile::tempdir().unwrap();

    // 1. Tampered file digest
    let tampered_dir = work.path().join("tampered");
    pack_bundle(
        sample_input(&repo, "sh check.sh"),
        &tampered_dir,
        BundleFormat::Dir,
    )
    .unwrap();
    fs::write(tampered_dir.join(PATCH_FILE), "tampered diff\n").unwrap();
    let err = verify_bundle(&VerifyOptions {
        bundle_path: tampered_dir,
        repo_override: None,
        out_verification: None,
        timeout_override: None,
    })
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("mismatch"),
        "expected digest/length mismatch error, got: {err}"
    );

    // 2. Missing file
    let missing_dir = work.path().join("missing");
    pack_bundle(
        sample_input(&repo, "sh check.sh"),
        &missing_dir,
        BundleFormat::Dir,
    )
    .unwrap();
    fs::remove_file(missing_dir.join(EVENTS_FILE)).unwrap();
    let err = load_and_verify_bundle(&missing_dir).unwrap_err();
    assert!(err.to_string().contains("missing required file"));

    // 3. Non-clean patch application
    let bad_patch_dir = work.path().join("bad-patch");
    let mut bad_input = sample_input(&repo, "sh check.sh");
    bad_input.patch = concat!(
        "diff --git a/answer.txt b/answer.txt\n",
        "--- a/answer.txt\n",
        "+++ b/answer.txt\n",
        "@@ -1 +1 @@\n",
        "-nonexistent_line\n",
        "+correct\n",
    )
    .to_string();
    pack_bundle(bad_input, &bad_patch_dir, BundleFormat::Dir).unwrap();
    let report = verify_bundle(&VerifyOptions {
        bundle_path: bad_patch_dir,
        repo_override: None,
        out_verification: None,
        timeout_override: None,
    })
    .await
    .unwrap();
    assert_eq!(report.status, "fail");
    assert!(!report.patch_applied);

    // 4. Failing verifier command
    let fail_test_dir = work.path().join("fail-test");
    pack_bundle(
        sample_input(&repo, "grep -qx 'impossible' answer.txt"),
        &fail_test_dir,
        BundleFormat::Dir,
    )
    .unwrap();
    let report = verify_bundle(&VerifyOptions {
        bundle_path: fail_test_dir,
        repo_override: None,
        out_verification: None,
        timeout_override: None,
    })
    .await
    .unwrap();
    assert_eq!(report.status, "fail");
    assert!(report.patch_applied);
    assert!(!report.commands[0].passed);
}

#[test]
fn zip_rejects_path_traversal_and_symlinks() {
    let work = tempfile::tempdir().unwrap();

    // Path traversal entry
    let traversal_zip = work.path().join("traversal.zip");
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&traversal_zip).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("../escape.txt", opts).unwrap();
        zip.write_all(b"escaped").unwrap();
        zip.finish().unwrap();
    }
    let err = load_and_verify_bundle(&traversal_zip).unwrap_err();
    assert!(
        err.to_string().contains("unsafe zip entry path"),
        "expected unsafe zip entry error, got: {err}"
    );

    // Symlink entry
    let symlink_zip = work.path().join("symlink.zip");
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&symlink_zip).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.add_symlink(MANIFEST_FILE, "/etc/passwd", opts).unwrap();
        zip.finish().unwrap();
    }
    let err = load_and_verify_bundle(&symlink_zip).unwrap_err();
    assert!(
        err.to_string().contains("symlink"),
        "expected symlink rejection, got: {err}"
    );
}

#[tokio::test]
async fn large_patch_over_32kb_verifies_cleanly() {
    let repo = create_test_repo();
    let work = tempfile::tempdir().unwrap();
    let bundle_zip = work.path().join("large-patch.zip");

    let large_body: String = (0..1000)
        .map(|i| format!("+line_{i:04}_abcdefghijklmnopqrstuvwxyz_0123456789\n"))
        .collect();
    assert!(large_body.len() > 40_000);
    let large_patch = format!(
        "diff --git a/big.txt b/big.txt\nnew file mode 100644\n--- /dev/null\n+++ b/big.txt\n@@ -0,0 +1,1000 @@\n{large_body}"
    );

    let mut input = sample_input(&repo, "test -f big.txt && wc -l big.txt | grep -q 1000");
    input.patch = large_patch;
    pack_bundle(input, &bundle_zip, BundleFormat::Zip).unwrap();

    let report = verify_bundle(&VerifyOptions {
        bundle_path: bundle_zip,
        repo_override: None,
        out_verification: None,
        timeout_override: None,
    })
    .await
    .unwrap();
    assert_eq!(report.status, "pass");
    assert!(report.patch_applied);
}

#[test]
fn mock_replay_is_deterministic_and_checks_assertions() {
    let repo = create_test_repo();
    let work = tempfile::tempdir().unwrap();
    let bundle_zip = work.path().join("mock-replay.zip");
    pack_bundle(
        sample_input(&repo, "sh check.sh"),
        &bundle_zip,
        BundleFormat::Zip,
    )
    .unwrap();

    let receipt_path = work.path().join("receipt.json");
    let r1 = replay_mock(&bundle_zip, Some(&receipt_path)).expect("mock replay 1");
    let r2 = replay_mock(&bundle_zip, None).expect("mock replay 2");

    assert!(r1.passed);
    assert!(r1.offline);
    assert_eq!(r1.event_count, 4);
    assert_eq!(r1.assertions.len(), 2);
    assert!(receipt_path.is_file());
    assert_eq!(
        serde_json::to_value(&r1).unwrap(),
        serde_json::to_value(&r2).unwrap()
    );

    // Failing assertion produces passed == false
    let failing_bundle = work.path().join("mock-fail");
    let mut failing_input = sample_input(&repo, "sh check.sh");
    failing_input.events.push(json!({
        "seq": 5,
        "kind": "assertion",
        "name": "strict_check",
        "status": "fail",
        "payload": {"passed": false}
    }));
    pack_bundle(failing_input, &failing_bundle, BundleFormat::Dir).unwrap();
    let failed_receipt = replay_mock(&failing_bundle, None).expect("mock replay fail");
    assert!(!failed_receipt.passed);
}

#[tokio::test]
async fn live_replay_swaps_runner_and_model_and_emits_verifiable_bundle() {
    let repo = create_test_repo();
    let work = tempfile::tempdir().unwrap();
    let source_bundle = work.path().join("source.zip");
    pack_bundle(
        sample_input(&repo, "sh check.sh"),
        &source_bundle,
        BundleFormat::Zip,
    )
    .unwrap();

    let replayed_bundle = work.path().join("replayed.zip");
    let runner_cmd = concat!(
        "printf 'correct\\n' > answer.txt && ",
        "printf '{\"seq\":1,\"kind\":\"model\",\"name\":\"swapped-runner\",\"status\":\"pass\",\"payload\":{\"model\":\"%s\"}}\\n' \"$TASK_BUNDLE_MODEL\" > \"$TASK_BUNDLE_EVENTS_OUT\""
    );

    let (summary, passed) = replay_live(&LiveReplayOptions {
        bundle_path: source_bundle.clone(),
        runner_cmd: runner_cmd.to_string(),
        model_override: Some("model-beta".to_string()),
        provider_override: Some("anthropic".to_string()),
        runner_id_override: Some("swapped-cli".to_string()),
        repo_override: None,
        out_bundle: replayed_bundle.clone(),
        format: BundleFormat::Zip,
        timeout_override: Some(30),
    })
    .await
    .expect("live replay");

    assert!(passed, "live replay summary: {summary}");
    assert!(replayed_bundle.is_file());

    let loaded = load_and_verify_bundle(&replayed_bundle).expect("load replayed bundle");
    assert_eq!(loaded.metadata.model_id, "model-beta");
    assert_eq!(loaded.metadata.provider, "anthropic");
    assert_eq!(loaded.metadata.runner_id, "swapped-cli");
    assert_eq!(
        loaded.metadata.replay_of.as_ref().unwrap().source_model_id,
        "model-alpha"
    );

    // Replayed bundle must pass offline verification via CLI as well.
    let cli_args = Args::parse(
        vec![
            "verify".to_string(),
            replayed_bundle.to_string_lossy().into_owned(),
        ]
        .into_iter(),
        &[],
    )
    .unwrap();
    let (cli_val, cli_code): (Value, i32) = run_cli(cli_args).await.expect("cli verify");
    assert_eq!(cli_code, 0);
    assert_eq!(cli_val["status"], "pass");
}
