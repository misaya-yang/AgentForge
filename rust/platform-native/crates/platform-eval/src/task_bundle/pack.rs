//! Packing coding task artifacts into a scrubbed, content-addressed task bundle.

use super::{
    BUNDLE_FORMAT_VERSION, BUNDLE_SCHEMA_VERSION, BundleFormat, EVENTS_FILE, FileDigest,
    MANIFEST_FILE, METADATA_FILE, Manifest, Metadata, PATCH_FILE, TASK_FILE, TaskSpec,
    VERIFICATION_FILE,
    archive::{compute_bundle_digest, write_bundle},
    parse_events_jsonl,
    redaction::{redact_text, safe_value},
    render_events_jsonl, validate_metadata, validate_task,
};
use crate::{Result, canonical::sha256};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Debug, Clone)]
pub struct PackInput {
    pub task: Value,
    pub events: Vec<Value>,
    pub patch: String,
    pub verification: Option<Value>,
    pub metadata: Value,
}

#[derive(Debug, Clone)]
pub struct PackResult {
    pub manifest: Manifest,
    pub format: BundleFormat,
}

pub fn load_pack_input_from_files(
    task_path: &Path,
    events_path: &Path,
    patch_path: &Path,
    metadata_path: &Path,
    verification_path: Option<&Path>,
) -> Result<PackInput> {
    let task: Value = serde_json::from_slice(&fs::read(task_path)?)
        .map_err(|e| format!("failed to parse task file '{}': {e}", task_path.display()))?;
    let events_raw = fs::read_to_string(events_path).map_err(|e| {
        format!(
            "failed to read events file '{}': {e}",
            events_path.display()
        )
    })?;
    let events = parse_events_jsonl(&events_raw)?;
    let patch = fs::read_to_string(patch_path)
        .map_err(|e| format!("failed to read patch file '{}': {e}", patch_path.display()))?;
    let metadata: Value = serde_json::from_slice(&fs::read(metadata_path)?).map_err(|e| {
        format!(
            "failed to parse metadata file '{}': {e}",
            metadata_path.display()
        )
    })?;
    let verification = match verification_path {
        Some(path) => {
            let v: Value = serde_json::from_slice(&fs::read(path)?).map_err(|e| {
                format!(
                    "failed to parse verification file '{}': {e}",
                    path.display()
                )
            })?;
            Some(v)
        }
        None => None,
    };
    Ok(PackInput {
        task,
        events,
        patch,
        verification,
        metadata,
    })
}

/// Scrub secrets, validate required fields, compute SHA-256 digests, and write the bundle.
pub fn pack_bundle(input: PackInput, out_path: &Path, format: BundleFormat) -> Result<PackResult> {
    let scrubbed_task_val = safe_value(&input.task);
    let task: TaskSpec = serde_json::from_value(scrubbed_task_val.clone())
        .map_err(|e| format!("invalid task.json fields: {e}"))?;
    validate_task(&task)?;

    let scrubbed_metadata_val = safe_value(&input.metadata);
    let metadata: Metadata = serde_json::from_value(scrubbed_metadata_val.clone())
        .map_err(|e| format!("invalid metadata.json fields: {e}"))?;
    validate_metadata(&metadata)?;

    let mut scrubbed_events = Vec::with_capacity(input.events.len());
    for (idx, event) in input.events.iter().enumerate() {
        if !event.is_object() {
            return Err(format!("events.jsonl entry {} must be a JSON object", idx + 1).into());
        }
        scrubbed_events.push(safe_value(event));
    }

    let scrubbed_patch = redact_text(&input.patch);

    let scrubbed_verification = match input.verification {
        Some(v) => {
            let safe = safe_value(&v);
            if !safe.is_object() {
                return Err("verification.json must be a JSON object".into());
            }
            safe
        }
        None => json!({
            "status": "unverified",
            "offline": true,
            "manifest_valid": true,
            "patch_applied": false,
            "base_commit": task.base_commit,
            "commands": []
        }),
    };

    let task_bytes =
        format!("{}\n", serde_json::to_string_pretty(&scrubbed_task_val)?).into_bytes();
    let events_bytes = render_events_jsonl(&scrubbed_events)?.into_bytes();
    let patch_bytes = scrubbed_patch.into_bytes();
    let verification_bytes = format!(
        "{}\n",
        serde_json::to_string_pretty(&scrubbed_verification)?
    )
    .into_bytes();
    let metadata_bytes = format!(
        "{}\n",
        serde_json::to_string_pretty(&scrubbed_metadata_val)?
    )
    .into_bytes();

    let mut artifact_bytes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    artifact_bytes.insert(TASK_FILE.to_string(), task_bytes);
    artifact_bytes.insert(EVENTS_FILE.to_string(), events_bytes);
    artifact_bytes.insert(PATCH_FILE.to_string(), patch_bytes);
    artifact_bytes.insert(VERIFICATION_FILE.to_string(), verification_bytes);
    artifact_bytes.insert(METADATA_FILE.to_string(), metadata_bytes);

    let mut file_digests: BTreeMap<String, FileDigest> = BTreeMap::new();
    for (name, bytes) in &artifact_bytes {
        file_digests.insert(
            name.clone(),
            FileDigest {
                sha256: sha256(bytes),
                bytes: bytes.len() as u64,
            },
        );
    }

    let bundle_digest = compute_bundle_digest(&file_digests)?;
    let manifest = Manifest {
        schema_version: BUNDLE_SCHEMA_VERSION.to_string(),
        version: BUNDLE_FORMAT_VERSION.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        bundle_digest,
        files: file_digests,
    };

    let manifest_bytes = format!("{}\n", serde_json::to_string_pretty(&manifest)?).into_bytes();
    artifact_bytes.insert(MANIFEST_FILE.to_string(), manifest_bytes);

    write_bundle(out_path, format, &artifact_bytes)?;
    Ok(PackResult { manifest, format })
}
