//! On-disk screenshot artifacts and their manifest.

use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, Write};
use std::sync::MutexGuard;
use std::time::Duration;

use crate::handlers::now_ms;
use crate::protocol::Response;
use crate::state::PluginState;
use crate::workflow::journal::lock_within;

/// How long to wait for another process that is changing the manifest. That
/// takes milliseconds.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Most of a text artifact that `artifact_read` returns; the rest is on disk.
const MAX_TEXT_BYTES: usize = 64 * 1024;

/// Writes an encoded screenshot under a new name and records it in the
/// manifest, on a thread that may wait for the disk and for the manifest's
/// lock. `result` is the capture's report: type, size and annotations. A
/// `warning` in the answer means that the manifest does not have the file.
pub(crate) async fn save_screenshot_file(
    bytes: &[u8],
    result: &serde_json::Value,
    output_dir: Option<&str>,
    name_hint: Option<&str>,
    selector: Option<&str>,
    window_id: &str,
    state: &PluginState,
) -> Result<serde_json::Value, String> {
    let (bytes, result) = (bytes.to_vec(), result.clone());
    let [output_dir, name_hint, selector] =
        [output_dir, name_hint, selector].map(|text| text.map(str::to_owned));
    let (window_id, state) = (window_id.to_owned(), state.clone());
    tokio::task::spawn_blocking(move || {
        write_screenshot(
            &bytes,
            &result,
            output_dir.as_deref(),
            name_hint.as_deref(),
            selector.as_deref(),
            &window_id,
            &state,
        )
    })
    .await
    .unwrap_or_else(|e| Err(format!("Failed to save: {e}")))
}

fn write_screenshot(
    bytes: &[u8],
    result: &serde_json::Value,
    output_dir: Option<&str>,
    name_hint: Option<&str>,
    selector: Option<&str>,
    window_id: &str,
    state: &PluginState,
) -> Result<serde_json::Value, String> {
    let mime = result
        .get("mimeType")
        .and_then(|v| v.as_str())
        .unwrap_or("image/png");
    let ext = match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    };
    let dir = output_dir
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.artifacts_dir().join("screenshots"));
    fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "Failed to create screenshot artifact dir {}: {e}",
            dir.display()
        )
    })?;
    let hint = name_hint
        .or(selector)
        .map(slug)
        .unwrap_or_else(|| "full".to_string());
    let created_at = now_ms();
    let window_slug = slug(window_id);
    let requested = dir.join(format!(
        "{created_at}-app-{window_slug}-{}-{hint}-{}.{}",
        if selector.is_some() {
            "element"
        } else {
            "full"
        },
        uuid8(),
        ext
    ));
    let (path, resolved_from_collision) = write_unique_artifact(&requested, bytes)?;
    let artifact_id = format!(
        "shot_{}",
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("screenshot")
    );
    let capture_kind = if selector.is_some() {
        "element"
    } else {
        "full"
    };
    let mut artifact = serde_json::json!({
        "artifactId": artifact_id.clone(),
        "id": artifact_id,
        "kind": "screenshot",
        "captureKind": capture_kind,
        "path": path.to_string_lossy(),
        "requestedPath": requested.to_string_lossy(),
        "resolvedFromCollision": resolved_from_collision,
        "overwrote": false,
        "sha256": sha256_hex(bytes),
        "bytes": bytes.len(),
        "width": result.get("width").and_then(|v| v.as_u64()).unwrap_or(0),
        "height": result.get("height").and_then(|v| v.as_u64()).unwrap_or(0),
        "format": ext,
        "createdAt": created_at,
        "createdAtMs": created_at,
        "source": if selector.is_some() { "selector" } else { "full_window" },
        "selector": selector,
        "windowId": window_id,
        "annotated": result.get("annotated").cloned().unwrap_or(serde_json::Value::Bool(false)),
        "annotations": result.get("annotations").cloned().unwrap_or(serde_json::Value::Null),
        "snapshotId": result.get("snapshotId").cloned().unwrap_or(serde_json::Value::Null),
        "refsPath": result.get("refsPath").cloned().unwrap_or(serde_json::Value::Null),
        "rectCssPx": result.get("rectCssPx").cloned().unwrap_or(serde_json::Value::Null),
        "devicePixelRatio": result.get("devicePixelRatio").cloned().unwrap_or(serde_json::Value::Null),
    });
    if let Err(e) = append_artifact_manifest(state, &artifact) {
        artifact["warning"] = serde_json::json!({
            "code": "artifact_not_listed",
            "message": format!("the file is saved but not listed, so use its path instead of its id: {e}"),
        });
    }
    Ok(artifact)
}

fn artifact_manifest_path(state: &PluginState) -> std::path::PathBuf {
    state.artifacts_dir().join("manifest.jsonl")
}

/// Keeps others from changing the manifest: the threads of this process, and
/// through the lock file the app's other instances and the CLI. The lock is
/// not on the manifest itself, because a prune replaces that file. This waits:
/// call it inside `spawn_blocking`.
fn lock_manifest(state: &PluginState) -> Result<(MutexGuard<'_, ()>, File), String> {
    let dir = state.artifacts_dir();
    let path = dir.join("manifest.lock");
    let file = fs::create_dir_all(&dir)
        .and_then(|()| {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
        })
        .map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    // An error means that this file system has no locks.
    if matches!(lock_within(&file, LOCK_WAIT), Ok(false)) {
        return Err(format!("{} is locked by another process", path.display()));
    }
    // Not taken first: waiting threads would then time out one after the other.
    let threads = state
        .artifact_manifest_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    Ok((threads, file))
}

fn append_artifact_manifest(
    state: &PluginState,
    artifact: &serde_json::Value,
) -> Result<(), String> {
    let _lock = lock_manifest(state)?;
    let path = artifact_manifest_path(state);
    // One write, so that lines do not mix with those of a CLI that takes no lock.
    let line = format!("{artifact}\n");
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|e| format!("Failed to write artifact manifest {}: {e}", path.display()))
}

fn write_unique_artifact(
    requested: &std::path::Path,
    bytes: &[u8],
) -> Result<(std::path::PathBuf, bool), String> {
    for attempt in 0..50 {
        let candidate = if attempt == 0 {
            requested.to_path_buf()
        } else {
            let stem = requested
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("screenshot");
            let ext = requested
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("png");
            requested.with_file_name(format!("{stem}-{attempt:04}-{}.{ext}", uuid8()))
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(bytes)
                    .map_err(|e| format!("Failed to write {}: {e}", candidate.display()))?;
                let _ = file.sync_all();
                return Ok((candidate, attempt > 0));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to write {}: {e}", candidate.display())),
        }
    }
    Err("failed to allocate unique screenshot path after 50 attempts".to_string())
}

pub(crate) fn slug(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "capture".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

pub(crate) fn uuid8() -> String {
    let mut id = uuid::Uuid::new_v4().simple().to_string();
    id.truncate(8);
    id
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub async fn artifact_list(
    id: &str,
    kind: Option<&str>,
    limit: usize,
    state: &PluginState,
) -> Response {
    let mut entries = read_artifact_manifest(state);
    if let Some(kind) = kind {
        entries.retain(|entry| {
            entry
                .get("kind")
                .and_then(|v| v.as_str())
                .or_else(|| entry.get("captureKind").and_then(|v| v.as_str()))
                == Some(kind)
        });
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(created_at(entry)));
    entries.truncate(limit);
    Response::success(
        id.to_string(),
        serde_json::json!({ "count": entries.len(), "artifacts": entries }),
    )
}

pub async fn artifact_read(id: &str, artifact: &str, state: &PluginState) -> Response {
    let Some(entry) = find_artifact_entry(state, artifact) else {
        return Response::error(id.to_string(), format!("Artifact not found: {artifact}"));
    };
    let Some(path) = entry.get("path").and_then(|v| v.as_str()) else {
        return Response::error(id.to_string(), "Artifact entry has no path");
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Response::error(id.to_string(), format!("Failed to read {path}: {e}"));
        }
    };
    let mut result = serde_json::json!({
        "path": path,
        "bytes": bytes.len(),
        "mimeType": "application/octet-stream",
    });
    if let Some(mime) = image_type(&bytes) {
        result["mimeType"] = serde_json::json!(mime);
        result["base64"] =
            serde_json::json!(base64::engine::general_purpose::STANDARD.encode(bytes));
    } else if let Ok(text) = std::str::from_utf8(&bytes) {
        let mut end = text.len().min(MAX_TEXT_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        result["mimeType"] = serde_json::json!("text/plain");
        result["text"] = serde_json::json!(text[..end]);
        result["truncated"] = serde_json::json!(end < text.len());
    }
    result["artifact"] = entry;
    Response::success(id.to_string(), result)
}

/// The type of an image file, judged by its content.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

pub async fn artifact_compare(
    id: &str,
    before: &str,
    after: &str,
    threshold: f64,
    state: &PluginState,
) -> Response {
    let before_path = match resolve_artifact_or_path(state, before) {
        Some(path) => path,
        None => return Response::error(id.to_string(), format!("Artifact not found: {before}")),
    };
    let after_path = match resolve_artifact_or_path(state, after) {
        Some(path) => path,
        None => return Response::error(id.to_string(), format!("Artifact not found: {after}")),
    };
    if same_path(&before_path, &after_path) {
        return Response::not_dispatched(
            id.to_string(),
            "invalid_arguments",
            "Refusing to compare the same path",
        );
    }
    // Decoding two full windows takes seconds in an unoptimized build.
    let compared = tokio::task::spawn_blocking(move || {
        let read = |path: &std::path::Path| {
            fs::read(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))
        };
        let mut result = compare_files(&read(&before_path)?, &read(&after_path)?)?;
        result["threshold"] = serde_json::json!(threshold);
        result["passed"] = serde_json::json!(
            result["percentDifferent"]
                .as_f64()
                .is_some_and(|share| share <= threshold)
        );
        result["beforePath"] = serde_json::json!(before_path);
        result["afterPath"] = serde_json::json!(after_path);
        Ok::<_, String>(result)
    })
    .await
    .unwrap_or_else(|e| Err(format!("Failed to compare: {e}")));
    match compared {
        Ok(result) => Response::success(id.to_string(), result),
        Err(e) => Response::error(id.to_string(), e),
    }
}

/// How much two files differ: images by their pixels, anything else by bytes.
/// `percentDifferent` is a share from 0 to 1.
fn compare_files(before: &[u8], after: &[u8]) -> Result<serde_json::Value, String> {
    let types = [image_type(before), image_type(after)];
    let images = !types.contains(&None);
    #[cfg(feature = "capture-codec")]
    if images {
        let decode = |name: &str, bytes: &[u8]| {
            image::load_from_memory(bytes)
                .map(|image| image.into_rgba8())
                .map_err(|e| format!("Failed to decode the {name} image: {e}"))
        };
        let one_jpeg = types[0] != types[1] && types.contains(&Some("image/jpeg"));
        let mut result = compare_pixels(
            &decode("before", before)?,
            &decode("after", after)?,
            one_jpeg,
        );
        result["beforeMimeType"] = serde_json::json!(types[0]);
        result["afterMimeType"] = serde_json::json!(types[1]);
        return Ok(result);
    }
    let different = before.iter().zip(after).filter(|(a, b)| a != b).count()
        + before.len().abs_diff(after.len());
    Ok(serde_json::json!({
        "metric": "byte-diff",
        "pixelComparison": false,
        "reason": if images { "no_image_decoder" } else { "not_images" },
        "bytesDifferent": different,
        "percentDifferent": different as f64 / before.len().max(after.len()).max(1) as f64,
    }))
}

/// A pixel differs when any of its channels does. Images of different sizes
/// have no pixel share: every pixel may have moved. The same goes for a JPEG
/// and an image in another format: JPEG changes almost every pixel a little.
#[cfg(feature = "capture-codec")]
fn compare_pixels(
    before: &image::RgbaImage,
    after: &image::RgbaImage,
    one_jpeg: bool,
) -> serde_json::Value {
    let size = |image: &image::RgbaImage| serde_json::json!({ "width": image.width(), "height": image.height() });
    let sizes = (size(before), size(after));
    let resized = before.dimensions() != after.dimensions();
    if resized || one_jpeg {
        let (metric, reason) = if resized {
            ("size-diff", "size_changed")
        } else {
            ("format-diff", "format_changed")
        };
        return serde_json::json!({
            "metric": metric,
            "pixelComparison": false,
            "reason": reason,
            "beforeSize": sizes.0,
            "afterSize": sizes.1,
        });
    }
    let row = before.width() as usize * 4;
    let mut different = 0;
    for (before, after) in before.chunks(row).zip(after.chunks(row)) {
        // Most rows are equal, and comparing them whole is fast in any build.
        if before != after {
            different += before
                .as_chunks::<4>()
                .0
                .iter()
                .zip(after.as_chunks::<4>().0)
                .filter(|(before, after)| before != after)
                .count();
        }
    }
    serde_json::json!({
        "metric": "pixel-diff",
        "pixelComparison": true,
        "beforeSize": sizes.0,
        "afterSize": sizes.1,
        "pixelsDifferent": different,
        "percentDifferent": different as f64 / (before.len() / 4) as f64,
    })
}

pub async fn artifact_prune(
    id: &str,
    keep: usize,
    kind: Option<&str>,
    delete_files: bool,
    state: &PluginState,
) -> Response {
    let (kind, state) = (kind.map(str::to_owned), state.clone());
    let pruned =
        tokio::task::spawn_blocking(move || prune(keep, kind.as_deref(), delete_files, &state))
            .await
            .unwrap_or_else(|e| Err(format!("Failed to prune: {e}")));
    match pruned {
        Ok(result) => Response::success(id.to_string(), result),
        Err(e) => Response::error(id.to_string(), e),
    }
}

fn prune(
    keep: usize,
    kind: Option<&str>,
    delete_files: bool,
    state: &PluginState,
) -> Result<serde_json::Value, String> {
    let path = artifact_manifest_path(state);
    // Nobody may add a line between the read and the rewrite: it would be lost.
    // Programs up to 0.17.12 take no lock and can still lose one that way.
    let lock = lock_manifest(state)?;
    let mut entries = read_artifact_manifest(state);
    let matches_kind = |entry: &serde_json::Value| {
        let Some(kind) = kind else {
            return true;
        };
        entry
            .get("kind")
            .and_then(|v| v.as_str())
            .or_else(|| entry.get("captureKind").and_then(|v| v.as_str()))
            == Some(kind)
    };

    entries.sort_by_key(|entry| std::cmp::Reverse(created_at(entry)));

    let mut kept = Vec::with_capacity(entries.len());
    let mut pruned = Vec::new();
    let mut matched = 0usize;
    for entry in entries {
        if matches_kind(&entry) {
            if matched < keep {
                matched += 1;
                kept.push(entry);
            } else {
                pruned.push(entry);
            }
        } else {
            kept.push(entry);
        }
    }

    let manifest: String = kept.iter().map(|entry| format!("{entry}\n")).collect();
    // The new manifest replaces the old one whole, and before any file goes:
    // a prune that fails has changed nothing.
    let replacement = path.with_extension("jsonl.tmp");
    fs::write(&replacement, manifest)
        .and_then(|()| fs::rename(&replacement, &path))
        .map_err(|e| format!("Failed to write artifact manifest {}: {e}", path.display()))?;
    drop(lock);

    // A file that was written again belongs to the newer entry.
    let in_use: HashSet<_> = kept
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    let mut deleted_files = 0usize;
    let mut delete_errors = Vec::new();
    if delete_files {
        for entry in &pruned {
            let Some(path) = entry["path"].as_str().filter(|path| !in_use.contains(path)) else {
                continue;
            };
            match fs::remove_file(path) {
                Ok(()) => deleted_files += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => delete_errors.push(format!("{path}: {e}")),
            }
        }
    }

    Ok(serde_json::json!({
        "kept": kept.len(),
        "pruned": pruned.len(),
        "deletedFiles": deleted_files,
        "deleteErrors": delete_errors,
        "manifest": path,
    }))
}

/// Reading takes no lock: a prune replaces the file as a whole, and a line that
/// is not complete yet is skipped.
fn read_artifact_manifest(state: &PluginState) -> Vec<serde_json::Value> {
    let path = artifact_manifest_path(state);
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = std::io::BufReader::new(file);
    reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok())
        .collect()
}

fn created_at(entry: &serde_json::Value) -> u64 {
    entry
        .get("createdAtMs")
        .or_else(|| entry.get("createdAt"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
}

/// The newest one counts: the id comes from the file's name, and the CLI's
/// callers choose that themselves, in every instance.
fn find_artifact_entry(state: &PluginState, id_or_path: &str) -> Option<serde_json::Value> {
    read_artifact_manifest(state)
        .into_iter()
        .filter(|entry| {
            entry
                .get("artifactId")
                .or_else(|| entry.get("id"))
                .and_then(|v| v.as_str())
                == Some(id_or_path)
                || entry.get("path").and_then(|v| v.as_str()) == Some(id_or_path)
        })
        .max_by_key(created_at)
}

fn resolve_artifact_or_path(state: &PluginState, id_or_path: &str) -> Option<std::path::PathBuf> {
    let direct = std::path::PathBuf::from(id_or_path);
    if direct.exists() {
        return Some(direct);
    }
    find_artifact_entry(state, id_or_path).and_then(|entry| {
        entry
            .get("path")
            .and_then(|v| v.as_str())
            .map(std::path::PathBuf::from)
    })
}

pub(crate) fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_hex_spans_padding_and_block_boundaries() {
        for (bytes, digest) in [
            (
                &b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"[..],
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                &[b'a'; 1000],
                "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3",
            ),
            (
                b"",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
        ] {
            assert_eq!(sha256_hex(bytes), digest);
        }
    }

    #[test]
    fn artifact_compare_same_path_guard_detects_identical_paths() {
        assert!(same_path(
            Path::new("/tmp/connector-shot.png"),
            Path::new("/tmp/connector-shot.png")
        ));
    }

    fn state() -> PluginState {
        let dir =
            std::env::temp_dir().join(format!("connector-artifacts-{}", uuid::Uuid::new_v4()));
        PluginState::new(dir).unwrap()
    }

    /// Records a file with this content, like a saved screenshot.
    fn artifact(state: &PluginState, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = state.log_dir.join(name);
        fs::write(&path, bytes).unwrap();
        let entry = serde_json::json!({"artifactId": name, "kind": "test", "path": path, "createdAtMs": now_ms()});
        append_artifact_manifest(state, &entry).unwrap();
        path
    }

    /// The result, or the code of a failure that had no effect.
    fn answer(response: Response) -> Result<serde_json::Value, String> {
        let outcome = response.into_outcome("artifact");
        match outcome.error {
            None => Ok(outcome.data),
            Some(error) => {
                assert_eq!(
                    outcome.effect,
                    connector_client::outcome::EffectStatus::None
                );
                assert_ne!(
                    outcome.execution,
                    connector_client::outcome::ExecutionStatus::OutcomeUnknown
                );
                Err(error.code)
            }
        }
    }

    #[test]
    fn screenshots_saved_in_the_same_instant_get_their_own_files() {
        let state = state();
        let ids: std::collections::HashSet<_> = (0..100).map(|_| uuid8()).collect();
        assert_eq!(ids.len(), 100);
        assert!(ids.iter().all(|id| id.len() == 8));
        let saved: Vec<_> = (0..20u8)
            .map(|shot| {
                let report = serde_json::json!({"mimeType": "image/webp", "width": 3});
                let saved =
                    write_screenshot(&[shot], &report, None, Some("same"), None, "main", &state)
                        .unwrap();
                assert_eq!(saved["overwrote"], false);
                assert_eq!(saved["resolvedFromCollision"], false);
                assert_eq!(
                    (&saved["format"], &saved["width"]),
                    (&"webp".into(), &3.into())
                );
                saved["path"].as_str().unwrap().to_owned()
            })
            .collect();
        for (shot, path) in (0..20u8).zip(&saved) {
            assert_eq!(fs::read(path).unwrap(), [shot]);
        }
    }

    #[tokio::test]
    async fn artifact_read_returns_images_as_images_and_bounds_text() {
        let state = state();
        for (name, content, mime) in [
            ("a.png", &b"\x89PNG\r\n\x1a\nrest"[..], "image/png"),
            ("a.jpg", b"\xff\xd8\xff\xe0rest", "image/jpeg"),
            ("a.webp", b"RIFF\x10\0\0\0WEBPrest", "image/webp"),
        ] {
            let path = artifact(&state, name, content);
            let mut read = answer(artifact_read("r", name, &state).await).unwrap();
            assert_eq!(read["path"], serde_json::json!(path));
            assert_eq!(
                (&read["mimeType"], &read["bytes"]),
                (&mime.into(), &content.len().into())
            );
            assert_eq!(read["artifact"]["artifactId"], name);
            let images = connector_client::inspection::lift_images(&mut read);
            assert_eq!(images[0]["mimeType"], mime);
            assert!(read.get("base64").is_none());
        }

        let long = format!(
            "{}\u{1f512}{}",
            "x".repeat(MAX_TEXT_BYTES - 1),
            "y".repeat(9)
        );
        for (name, content, text, truncated) in [
            ("short.txt", "plain", "plain", false),
            ("long.txt", &long, &long[..MAX_TEXT_BYTES - 1], true),
        ] {
            artifact(&state, name, content.as_bytes());
            let read = answer(artifact_read("r", name, &state).await).unwrap();
            assert_eq!(read["text"], text);
            assert_eq!(read["truncated"], truncated);
            assert_eq!(
                (&read["mimeType"], &read["bytes"]),
                (&"text/plain".into(), &content.len().into())
            );
            assert!(read.get("base64").is_none());
        }

        artifact(&state, "other", &[0, 159, 146, 150]);
        let read = answer(artifact_read("r", "other", &state).await).unwrap();
        assert_eq!(read["mimeType"], "application/octet-stream");
        assert!(read.get("base64").is_none() && read.get("text").is_none());
    }

    #[tokio::test]
    async fn missing_and_unreadable_artifacts_are_definite_failures_without_effect() {
        let state = state();
        artifact(&state, "a", b"a");
        fs::remove_file(artifact(&state, "gone", b"b")).unwrap();
        let folder = state.log_dir.to_str().unwrap();
        for after in ["unknown", "gone", folder] {
            let compared = artifact_compare("r", "a", after, 1.0, &state).await;
            assert_eq!(answer(compared).unwrap_err(), "execution_failed", "{after}");
            let read = artifact_read("r", after, &state).await;
            assert_eq!(answer(read).unwrap_err(), "execution_failed", "{after}");
        }
        let same = artifact_compare("r", "a", "a", 1.0, &state).await;
        assert_eq!(answer(same).unwrap_err(), "invalid_arguments");
    }

    #[tokio::test]
    async fn files_that_are_not_images_are_compared_by_bytes() {
        let state = state();
        artifact(&state, "a", b"abcd");
        artifact(&state, "b", b"abXdefgh");
        for (threshold, passed) in [(0.6, false), (0.625, true)] {
            let compared =
                answer(artifact_compare("r", "a", "b", threshold, &state).await).unwrap();
            assert_eq!(compared["metric"], "byte-diff");
            assert_eq!(compared["reason"], "not_images");
            assert_eq!(compared["pixelComparison"], false);
            assert_eq!(compared["bytesDifferent"], 5);
            assert!(compared.get("pixelsDifferent").is_none());
            assert_eq!(compared["percentDifferent"], 0.625);
            assert_eq!(
                (&compared["threshold"], &compared["passed"]),
                (&threshold.into(), &passed.into())
            );
        }
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn screenshots_are_compared_by_pixels_whatever_their_encoding() {
        use image::{ExtendedColorType, ImageEncoder, RgbaImage};
        let state = state();
        let picture = |width, height, dots: &[(u32, u32)]| {
            let mut image = RgbaImage::from_fn(width, height, |x, y| {
                image::Rgba([x as u8, y as u8, (x * y) as u8, 255])
            });
            for (x, y) in dots {
                image.put_pixel(*x, *y, image::Rgba([255, 0, 255, 255]));
            }
            image
        };
        let save = |name: &str, image: &RgbaImage, webp: bool| {
            let mut bytes = Vec::new();
            let (width, height, colour) = (image.width(), image.height(), ExtendedColorType::Rgba8);
            if webp {
                image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
                    .write_image(image, width, height, colour)
            } else {
                image::codecs::png::PngEncoder::new(&mut bytes)
                    .write_image(image, width, height, colour)
            }
            .unwrap();
            artifact(&state, name, &bytes);
        };
        save("before", &picture(40, 25, &[]), false);
        save("same", &picture(40, 25, &[]), true);
        // One early pixel changes most bytes of the compressed file after it.
        save(
            "dots",
            &picture(40, 25, &[(0, 0), (39, 24), (7, 24)]),
            false,
        );
        save("wider", &picture(41, 25, &[]), false);
        let compare = async |after: &str, threshold| {
            answer(artifact_compare("r", "before", after, threshold, &state).await).unwrap()
        };

        let same = compare("same", 0.0).await;
        assert_eq!(
            (&same["pixelsDifferent"], &same["passed"]),
            (&0.into(), &true.into())
        );
        for (threshold, passed) in [(0.0, false), (0.0029, false), (0.003, true)] {
            let dots = compare("dots", threshold).await;
            assert_eq!(dots["metric"], "pixel-diff");
            assert_eq!(dots["pixelComparison"], true);
            assert_eq!(dots["pixelsDifferent"], 3);
            assert_eq!(dots["percentDifferent"], 0.003);
            assert_eq!(dots["passed"], passed);
        }
        let wider = compare("wider", 1.0).await;
        assert_eq!(
            (&wider["reason"], &wider["passed"]),
            (&"size_changed".into(), &false.into())
        );
        assert_eq!(
            wider["beforeSize"],
            serde_json::json!({"width": 40, "height": 25})
        );
        assert_eq!(
            wider["afterSize"],
            serde_json::json!({"width": 41, "height": 25})
        );
        assert!(wider.get("percentDifferent").is_none());

        artifact(&state, "broken", b"\x89PNG\r\n\x1a\nnot a picture");
        let broken = artifact_compare("r", "before", "broken", 1.0, &state).await;
        assert_eq!(answer(broken).unwrap_err(), "execution_failed");
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn a_jpeg_is_only_compared_with_a_jpeg() {
        use image::ImageFormat::{Jpeg, Png, WebP};
        let state = state();
        let picture = image::RgbImage::from_fn(40, 25, |x, y| {
            image::Rgb([x as u8 * 6, y as u8 * 9, (x * y) as u8])
        });
        for (name, format) in [("png", Png), ("webp", WebP), ("jpeg", Jpeg), ("copy", Jpeg)] {
            let mut file = std::io::Cursor::new(Vec::new());
            picture.write_to(&mut file, format).unwrap();
            artifact(&state, name, file.get_ref());
        }
        for lossless in ["png", "webp"] {
            let compared = artifact_compare("r", lossless, "jpeg", 1.0, &state).await;
            let compared = answer(compared).unwrap();
            assert_eq!(compared["reason"], "format_changed", "{compared}");
            assert_eq!(
                (&compared["pixelComparison"], &compared["passed"]),
                (&false.into(), &false.into())
            );
            assert_eq!(compared["beforeMimeType"], format!("image/{lossless}"));
            assert_eq!(compared["afterMimeType"], "image/jpeg");
            assert_eq!(compared["beforeSize"], compared["afterSize"]);
            assert!(compared.get("percentDifferent").is_none());
        }
        let copy = answer(artifact_compare("r", "jpeg", "copy", 0.0, &state).await).unwrap();
        assert_eq!(
            (&copy["pixelsDifferent"], &copy["passed"]),
            (&0.into(), &true.into())
        );
    }

    #[tokio::test]
    async fn a_picture_that_cannot_be_listed_is_reported_with_its_path() {
        let state = state();
        // Fails like a list that stays locked, but at once.
        fs::create_dir_all(artifact_manifest_path(&state)).unwrap();
        let report = serde_json::json!({"mimeType": "image/png"});
        let saved = save_screenshot_file(b"picture", &report, None, None, None, "main", &state);
        let saved = saved.await.unwrap();
        let path = saved["path"].as_str().unwrap();
        assert_eq!(fs::read(path).unwrap(), b"picture");
        assert_eq!(saved["warning"]["code"], "artifact_not_listed");
        let reason = saved["warning"]["message"].as_str().unwrap();
        assert!(reason.contains("manifest.jsonl"), "{reason}");
    }

    #[tokio::test]
    async fn a_picture_outlives_the_instance_that_took_it() {
        let first = state();
        let second = PluginState::new(first.log_dir.clone()).unwrap();
        let own_directory = second.log_dir.clone();
        assert_ne!(own_directory, first.log_dir);
        let report = serde_json::json!({"mimeType": "image/png"});
        let picture = b"\x89PNG\r\n\x1a\nbefore the rebuild";
        let saved = save_screenshot_file(picture, &report, None, None, None, "main", &second);
        let saved = saved.await.unwrap();
        drop(second);
        fs::remove_dir_all(own_directory).unwrap();

        let id = saved["artifactId"].as_str().unwrap();
        let read = answer(artifact_read("r", id, &first).await).unwrap();
        assert_eq!(
            (&read["mimeType"], &read["bytes"]),
            (&"image/png".into(), &picture.len().into())
        );
        let listed = answer(artifact_list("r", None, 10, &first).await).unwrap();
        assert_eq!(listed["artifacts"][0]["artifactId"], id);
    }

    #[test]
    fn of_two_pictures_with_the_same_name_the_newer_one_is_meant() {
        let state = state();
        for (folder, created) in [("b", 2), ("c", 3), ("a", 1)] {
            let entry = serde_json::json!({
                "artifactId": "shot_before", "path": format!("/{folder}/before.png"),
                "createdAtMs": created,
            });
            append_artifact_manifest(&state, &entry).unwrap();
        }
        let found = find_artifact_entry(&state, "shot_before").unwrap();
        assert_eq!(found["path"], "/c/before.png");
    }

    #[tokio::test]
    async fn prune_keeps_what_another_process_is_just_adding() {
        let state = state();
        artifact(&state, "ours", b"ours");
        // What another instance or the CLI does, only slower.
        let manifest = artifact_manifest_path(&state);
        let lock = fs::File::create(manifest.with_file_name("manifest.lock")).unwrap();
        lock.lock().unwrap();
        let mut file = OpenOptions::new().append(true).open(&manifest).unwrap();
        let other = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            file.write_all(b"{\"artifactId\":\"theirs\"}\n").unwrap();
            drop(lock);
        });
        let pruned = answer(artifact_prune("r", 5, None, true, &state).await).unwrap();
        other.join().unwrap();
        assert_eq!(pruned["pruned"], 0);
        for id in ["ours", "theirs"] {
            assert!(find_artifact_entry(&state, id).is_some(), "{id}");
        }
    }

    #[tokio::test]
    async fn waiting_for_the_lock_leaves_the_runtime_free() {
        let state = state();
        fs::create_dir_all(state.artifacts_dir()).unwrap();
        // The other process lets go only when this runtime's one thread has time
        // for it.
        let held_elsewhere = || {
            let lock = File::create(state.artifacts_dir().join("manifest.lock")).unwrap();
            lock.lock().unwrap();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                drop(lock);
            }
        };
        let report = serde_json::json!({"mimeType": "image/png"});
        let save = save_screenshot_file(b"picture", &report, None, None, None, "main", &state);
        let (saved, ()) = tokio::join!(save, held_elsewhere());
        let prune = artifact_prune("r", 0, None, true, &state);
        let (pruned, ()) = tokio::join!(prune, held_elsewhere());
        // Without the lock, a save succeeds with a warning.
        assert_eq!(saved.unwrap().get("warning"), None);
        assert_eq!(answer(pruned).err(), None);
    }

    #[tokio::test]
    async fn prune_leaves_a_file_that_was_written_again() {
        let state = state();
        artifact(&state, "before.png", b"first");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let path = artifact(&state, "before.png", b"second");
        let pruned = answer(artifact_prune("r", 1, None, true, &state).await).unwrap();
        assert_eq!(
            (&pruned["pruned"], &pruned["deletedFiles"]),
            (&1.into(), &0.into())
        );
        assert_eq!(fs::read(path).unwrap(), b"second");
    }

    #[tokio::test]
    async fn prune_keeps_the_newest_and_changes_nothing_when_it_fails() {
        let state = state();
        let paths = ["a", "b", "c"].map(|name| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            artifact(&state, name, name.as_bytes())
        });
        fs::remove_file(&paths[0]).unwrap();
        let left = || paths.iter().filter(|path| path.exists()).count();

        // The replacement manifest cannot be written over a folder.
        let blocker = artifact_manifest_path(&state).with_extension("jsonl.tmp");
        fs::create_dir(&blocker).unwrap();
        let failed = artifact_prune("r", 1, None, true, &state).await;
        assert_eq!(answer(failed).unwrap_err(), "execution_failed");
        assert_eq!((left(), read_artifact_manifest(&state).len()), (2, 3));

        fs::remove_dir(&blocker).unwrap();
        let pruned = answer(artifact_prune("r", 1, None, true, &state).await).unwrap();
        assert_eq!((&pruned["kept"], &pruned["pruned"]), (&1.into(), &2.into()));
        // A file that was already gone is not an error.
        assert_eq!(pruned["deletedFiles"], 1);
        assert_eq!(pruned["deleteErrors"], serde_json::json!([]));
        assert_eq!((left(), paths[2].exists()), (1, true));
        assert_eq!(read_artifact_manifest(&state)[0]["artifactId"], "c");
    }
}
