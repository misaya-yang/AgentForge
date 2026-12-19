//! Safe directory and `.zip` archive I/O and manifest digest verification.

use super::{
    ALL_BUNDLE_FILES, BUNDLE_SCHEMA_VERSION, BundleFormat, EVENTS_FILE, FileDigest, LoadedBundle,
    MANIFEST_FILE, METADATA_FILE, Manifest, Metadata, PATCH_FILE, REQUIRED_ARTIFACTS, TASK_FILE,
    TaskSpec, VERIFICATION_FILE, is_lowercase_sha256, parse_events_jsonl, validate_metadata,
    validate_task,
};
use crate::{
    Result,
    canonical::{digest as canonical_digest, sha256},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::Path,
};

const MAX_MEMBER_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

pub fn valid_member_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && !name.starts_with('/')
        && name.split('/').all(|seg| !matches!(seg, "" | "." | ".."))
}

pub fn write_bundle(
    out_path: &Path,
    format: BundleFormat,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    match format {
        BundleFormat::Dir => {
            fs::create_dir_all(out_path)?;
            for (name, bytes) in files {
                if !valid_member_name(name) || name.contains('/') {
                    return Err(format!("unsafe bundle member name: '{name}'").into());
                }
                fs::write(out_path.join(name), bytes)?;
            }
            Ok(())
        }
        BundleFormat::Zip => {
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let file = fs::File::create(out_path)?;
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, bytes) in files {
                if !valid_member_name(name) || name.contains('/') {
                    return Err(format!("unsafe bundle member name: '{name}'").into());
                }
                zip.start_file(name, options)?;
                zip.write_all(bytes)?;
            }
            zip.finish()?;
            Ok(())
        }
    }
}

fn read_bundle_files(bundle_path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    if !bundle_path.exists() {
        return Err(format!("bundle path does not exist: {}", bundle_path.display()).into());
    }
    if bundle_path.is_dir() {
        read_bundle_dir(bundle_path)
    } else {
        read_bundle_zip(bundle_path)
    }
}

fn read_bundle_dir(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let expected: BTreeSet<&str> = ALL_BUNDLE_FILES.into_iter().collect();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "bundle directory contains non-UTF-8 filename")?;
        if !valid_member_name(&name) || name.contains('/') {
            return Err(format!("unsafe bundle entry name: '{name}'").into());
        }
        if file_type.is_symlink() || !file_type.is_file() {
            return Err(format!("bundle entry '{name}' must be a regular file").into());
        }
        if !expected.contains(name.as_str()) {
            return Err(format!("unexpected file in bundle directory: '{name}'").into());
        }
        let meta = entry.metadata()?;
        if meta.len() > MAX_MEMBER_BYTES {
            return Err(format!("bundle file '{name}' exceeds size limit").into());
        }
        files.insert(name, fs::read(entry.path())?);
    }
    Ok(files)
}

fn read_bundle_zip(zip_path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let file = fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let expected: BTreeSet<&str> = ALL_BUNDLE_FILES.into_iter().collect();
    let mut seen = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut total: u64 = 0;

    for i in 0..archive.len() {
        let member = archive.by_index(i)?;
        let name = member.name()?.into_owned();
        if !valid_member_name(&name) || name.contains('/') {
            return Err(format!("unsafe zip entry path: '{name}'").into());
        }
        if !seen.insert(name.clone()) {
            return Err(format!("duplicate zip entry: '{name}'").into());
        }
        if member.is_dir()
            || member.is_symlink()
            || member.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000)
        {
            return Err(format!("zip directory or symlink entry forbidden: '{name}'").into());
        }
        if !expected.contains(name.as_str()) {
            return Err(format!("unexpected zip entry: '{name}'").into());
        }
        if member.size() > MAX_MEMBER_BYTES {
            return Err(format!("zip entry '{name}' exceeds size limit").into());
        }
        total = total
            .checked_add(member.size())
            .ok_or("zip uncompressed size overflow")?;
        if total > MAX_TOTAL_BYTES {
            return Err("zip uncompressed size exceeds limit".into());
        }
        let mut bytes = Vec::with_capacity(member.size().min(1024 * 1024) as usize);
        member.take(MAX_MEMBER_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_MEMBER_BYTES {
            return Err(format!("zip entry '{name}' exceeded declared size limit").into());
        }
        files.insert(name, bytes);
    }
    Ok(files)
}

/// Load a directory or `.zip` task bundle and strictly verify its manifest, digests, and schemas.
pub fn load_and_verify_bundle(bundle_path: &Path) -> Result<LoadedBundle> {
    let files = read_bundle_files(bundle_path)?;

    for required in ALL_BUNDLE_FILES {
        if !files.contains_key(required) {
            return Err(format!("bundle missing required file '{required}'").into());
        }
    }

    let manifest_bytes = &files[MANIFEST_FILE];
    let manifest_val: Value = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("invalid manifest.json: {e}"))?;
    let manifest: Manifest = serde_json::from_value(manifest_val.clone())
        .map_err(|e| format!("manifest.json schema error: {e}"))?;

    if manifest.schema_version != BUNDLE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported bundle schema_version '{}', expected '{}'",
            manifest.schema_version, BUNDLE_SCHEMA_VERSION
        )
        .into());
    }
    if manifest.version.trim().is_empty() {
        return Err("manifest.json requires a non-empty 'version'".into());
    }

    let expected_artifacts: BTreeSet<String> = REQUIRED_ARTIFACTS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let manifest_keys: BTreeSet<String> = manifest.files.keys().cloned().collect();
    if manifest_keys != expected_artifacts {
        return Err(format!(
            "manifest.json 'files' keys mismatch: expected {:?}, got {:?}",
            expected_artifacts, manifest_keys
        )
        .into());
    }

    for (name, spec) in &manifest.files {
        if !is_lowercase_sha256(&spec.sha256) {
            return Err(format!(
                "manifest entry '{name}' requires a lowercase 64-hex sha256 digest"
            )
            .into());
        }
        let actual_bytes = files
            .get(name)
            .ok_or_else(|| format!("manifest entry '{name}' missing from bundle"))?;
        if actual_bytes.len() as u64 != spec.bytes {
            return Err(format!(
                "byte length mismatch for '{name}': manifest={} actual={}",
                spec.bytes,
                actual_bytes.len()
            )
            .into());
        }
        let actual_sha = sha256(actual_bytes);
        if actual_sha != spec.sha256 {
            return Err(format!(
                "sha256 digest mismatch for '{name}': expected={} actual={}",
                spec.sha256, actual_sha
            )
            .into());
        }
    }

    let expected_bundle_digest = compute_bundle_digest(&manifest.files)?;
    if manifest.bundle_digest != expected_bundle_digest {
        return Err(format!(
            "manifest bundle_digest mismatch: expected={} actual={}",
            expected_bundle_digest, manifest.bundle_digest
        )
        .into());
    }

    let task: TaskSpec =
        serde_json::from_slice(&files[TASK_FILE]).map_err(|e| format!("invalid task.json: {e}"))?;
    validate_task(&task)?;

    let events_text = std::str::from_utf8(&files[EVENTS_FILE])
        .map_err(|e| format!("events.jsonl is not valid UTF-8: {e}"))?;
    let events = parse_events_jsonl(events_text)?;

    let patch = String::from_utf8(files[PATCH_FILE].clone())
        .map_err(|e| format!("patch.diff is not valid UTF-8: {e}"))?;

    let verification: Value = serde_json::from_slice(&files[VERIFICATION_FILE])
        .map_err(|e| format!("invalid verification.json: {e}"))?;
    if !verification.is_object() {
        return Err("verification.json must be a JSON object".into());
    }

    let metadata: Metadata = serde_json::from_slice(&files[METADATA_FILE])
        .map_err(|e| format!("invalid metadata.json: {e}"))?;
    validate_metadata(&metadata)?;

    Ok(LoadedBundle {
        manifest,
        task,
        events,
        patch,
        verification,
        metadata,
    })
}

pub fn compute_bundle_digest(files: &BTreeMap<String, FileDigest>) -> Result<String> {
    let val = serde_json::to_value(files)?;
    Ok(canonical_digest(&val))
}
