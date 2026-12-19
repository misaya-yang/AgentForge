//! CLI subcommand dispatcher for `task_bundle {pack,verify,replay}`.

use super::{
    BundleFormat, EVENTS_FILE, METADATA_FILE, PATCH_FILE, TASK_FILE, VERIFICATION_FILE,
    pack::{load_pack_input_from_files, pack_bundle},
    replay::{LiveReplayOptions, replay_live, replay_mock},
    verify::{VerifyOptions, verify_bundle},
};
use crate::{Result, cli::Args};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: task_bundle {pack|verify|replay} [options]";

pub async fn run(args: Args) -> Result<(Value, i32)> {
    let subcommand = args.positional.first().map(String::as_str).unwrap_or("");
    match subcommand {
        "pack" => run_pack(args),
        "verify" => run_verify(args).await,
        "replay" => run_replay(args).await,
        _ => Err(USAGE.into()),
    }
}

fn run_pack(args: Args) -> Result<(Value, i32)> {
    if args.positional.len() != 1 {
        return Err(
            "usage: task_bundle pack [--input-dir DIR] --task FILE --events FILE --patch FILE --metadata FILE [--verification FILE] --out PATH [--format dir|zip]"
                .into(),
        );
    }
    args.reject_unknown(&[
        "input-dir",
        "task",
        "events",
        "patch",
        "metadata",
        "verification",
        "out",
        "format",
    ])?;

    let input_dir = args.options.get("input-dir").map(PathBuf::from);
    let resolve_required = |flag: &str, default_name: &str| -> Result<PathBuf> {
        if let Some(p) = args.options.get(flag) {
            Ok(PathBuf::from(p))
        } else if let Some(dir) = &input_dir {
            Ok(dir.join(default_name))
        } else {
            Err(format!("--{flag} (or --input-dir) is required").into())
        }
    };

    let task_path = resolve_required("task", TASK_FILE)?;
    let events_path = resolve_required("events", EVENTS_FILE)?;
    let patch_path = resolve_required("patch", PATCH_FILE)?;
    let metadata_path = resolve_required("metadata", METADATA_FILE)?;
    let verification_path = if let Some(p) = args.options.get("verification") {
        Some(PathBuf::from(p))
    } else if let Some(dir) = &input_dir {
        let candidate = dir.join(VERIFICATION_FILE);
        if candidate.is_file() {
            Some(candidate)
        } else {
            None
        }
    } else {
        None
    };

    let out_path = PathBuf::from(args.required("out")?);
    let format =
        BundleFormat::from_output_path(&out_path, args.options.get("format").map(String::as_str))?;

    let input = load_pack_input_from_files(
        &task_path,
        &events_path,
        &patch_path,
        &metadata_path,
        verification_path.as_deref(),
    )?;
    let result = pack_bundle(input, &out_path, format)?;

    Ok((
        json!({
            "status": "packed",
            "out": out_path.to_string_lossy(),
            "format": match result.format { BundleFormat::Dir => "dir", BundleFormat::Zip => "zip" },
            "manifest": result.manifest
        }),
        0,
    ))
}

async fn run_verify(args: Args) -> Result<(Value, i32)> {
    if args.positional.len() != 2 {
        return Err(
            "usage: task_bundle verify BUNDLE_PATH [--repo PATH] [--out FILE] [--timeout SECONDS]"
                .into(),
        );
    }
    args.reject_unknown(&["repo", "out", "timeout"])?;

    let bundle_path = PathBuf::from(&args.positional[1]);
    let repo_override = args.options.get("repo").map(PathBuf::from);
    let out_verification = args.options.get("out").map(PathBuf::from);
    let timeout_override = if args.options.contains_key("timeout") {
        Some(args.number::<u64>("timeout", 300)?)
    } else {
        None
    };

    let report = verify_bundle(&VerifyOptions {
        bundle_path,
        repo_override,
        out_verification,
        timeout_override,
    })
    .await?;

    let code = if report.status == "pass" { 0 } else { 1 };
    Ok((serde_json::to_value(&report)?, code))
}

async fn run_replay(args: Args) -> Result<(Value, i32)> {
    if args.positional.len() != 2 {
        return Err(
            "usage: task_bundle replay --mode {mock|live} BUNDLE_PATH [--runner CMD --out OUT_BUNDLE ...]"
                .into(),
        );
    }
    let mode = args.required("mode")?;
    let bundle_path = PathBuf::from(&args.positional[1]);

    match mode {
        "mock" => {
            args.reject_unknown(&["mode", "out"])?;
            let out_receipt = args.options.get("out").map(Path::new);
            let receipt = replay_mock(&bundle_path, out_receipt)?;
            let code = if receipt.passed { 0 } else { 1 };
            Ok((serde_json::to_value(&receipt)?, code))
        }
        "live" => {
            args.reject_unknown(&[
                "mode",
                "runner",
                "model",
                "provider",
                "runner-id",
                "repo",
                "out",
                "format",
                "timeout",
            ])?;
            let runner_cmd = args.required("runner")?.to_string();
            let out_bundle = PathBuf::from(args.required("out")?);
            let format = BundleFormat::from_output_path(
                &out_bundle,
                args.options.get("format").map(String::as_str),
            )?;
            let timeout_override = if args.options.contains_key("timeout") {
                Some(args.number::<u64>("timeout", 300)?)
            } else {
                None
            };
            let (summary, passed) = replay_live(&LiveReplayOptions {
                bundle_path,
                runner_cmd,
                model_override: args.options.get("model").cloned(),
                provider_override: args.options.get("provider").cloned(),
                runner_id_override: args.options.get("runner-id").cloned(),
                repo_override: args.options.get("repo").map(PathBuf::from),
                out_bundle,
                format,
                timeout_override,
            })
            .await?;
            let code = if passed { 0 } else { 1 };
            Ok((summary, code))
        }
        other => Err(format!("unsupported replay --mode '{other}'; expected mock or live").into()),
    }
}
