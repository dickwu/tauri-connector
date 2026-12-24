//! Screenshots: what to capture, the pipeline that takes it, and the file the
//! image ends up in. The flags decide the first two, never the last.

use super::interact::{older_plugin, page_command, selector_of_ref};
use super::snapshot::ref_table;
use super::*;
use crate::args::ScreenshotArgs;
use crate::snapshot::{parse_ref, save_ref_cache, RefEntry};
use base64::Engine;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Take a screenshot and save it to a file.
pub async fn screenshot(
    client: &ConnectorClient,
    resolved: &ResolvedConnection,
    args: ScreenshotArgs,
) -> Result<(), String> {
    let mut file = plan_file(&args, &app_label(resolved), &screenshots_dir(resolved))?;
    let request = protected_request(&args, file.format)?;
    let protected_only = args.inspection.protected_only();
    let plain = args.selector.is_none() && !args.annotate;
    if args.inspection.bring_to_front {
        focus_window(client).await?;
    }

    let mut unavailable = None;
    let mut taken = None;
    if protected_only || plain {
        match capture(client, resolved, Pipeline::Protected, request).await {
            Ok(report) => taken = Some((report, Pipeline::Protected)),
            Err(error) if protected_only || !pipeline_unavailable(&error) => {
                return Err(error.into())
            }
            Err(error) => unavailable = Some(error),
        }
    }
    let (mut report, pipeline) = match taken {
        Some(taken) => taken,
        None => {
            let command = render_command(&args, file.format);
            let report = capture(client, resolved, Pipeline::Any, command).await;
            if let (Err(_), Some(error)) = (&report, &unavailable) {
                eprintln!("note: a protected capture was tried first and failed: {error}");
            }
            (report?, Pipeline::Any)
        }
    };
    let labels = label_refs(client, window_id(), &report).await;

    let bytes = take_image(&mut report)?.ok_or("the app sent no image data")?;
    if let Some(sent) = image_format(&bytes).filter(|sent| *sent != file.format) {
        file.now_contains(sent);
    }
    let mut warnings = report["warnings"].as_array().cloned().unwrap_or_default();
    // Newer plugins name the pipeline they used and explain it themselves.
    if let (Some(error), true) = (unavailable, report["pipeline"].is_null()) {
        let code = error.code();
        warnings.push(json!({
            "code": "legacy_renderer",
            "message": format!("protected capture unavailable ({code}); used the legacy renderer"),
        }));
    }
    report["warnings"] = json!(warnings);
    print_warnings(&report);
    if let Some(note) = screenshot_fallback_note(report.get("fallback")) {
        eprintln!("note: {note}");
    }

    let subject = Subject {
        selector: args.selector.as_deref(),
        target: args.inspection.target.as_deref(),
        pipeline,
    };
    let saved = save(&file.path, &bytes, args.overwrite)?;
    let artifact = record(resolved, &report, &saved, &bytes, file.format, &subject);
    let refs = SnapshotRefs {
        refs: labels,
        snapshot_id: None,
        snapshot_mode: "ai".to_string(),
        replaces_stored: false,
    };
    let stored = save_ref_cache(resolved, window_id(), refs);
    print_json_result(Ok(screenshot_output(report, &saved, artifact)))?;
    stored
}

/// Which command takes the picture.
#[derive(Clone, Copy, PartialEq)]
enum Pipeline {
    /// `webview_screenshot`: masks protected fields and names its source. It
    /// needs the host's token when one is configured, and draws no labels.
    Protected,
    /// `screenshot`: works on every host, resolves refs and draws labels.
    Any,
}

fn protected_request(args: &ScreenshotArgs, format: &str) -> Result<Value, String> {
    let options = &args.inspection;
    let mut request = json!({
        "windowId": window_id(),
        "source": options.source.as_deref().unwrap_or("auto"),
        "format": format,
        "includeImage": true,
    });
    if let Some(quality) = args.quality {
        request["quality"] = json!(quality);
    }
    if let Some(target) = &options.target {
        request["target"] = serde_json::from_str(target)
            .map_err(|_| "invalid_arguments: --target must be structured locator JSON")?;
    }
    if let Some(redaction) = &options.redaction {
        request["redaction"] = json!(redaction);
    }
    if options.allow_window_preparation {
        request["allowWindowPreparation"] = json!(true);
    }
    if let Some(selector) = &args.selector {
        request["selector"] = json!(selector);
    }
    if let Some(width) = args.max_width {
        request["maxWidth"] = json!(width);
    }
    if args.annotate {
        request["annotate"] = json!(true);
    }
    Ok(request)
}

fn render_command(args: &ScreenshotArgs, format: &str) -> Value {
    let mut command = json!({
        "type": "screenshot",
        "window_id": window_id(),
        "format": format,
    });
    if let Some(quality) = args.quality {
        command["quality"] = json!(quality);
    }
    if let Some(selector) = &args.selector {
        command["selector"] = json!(selector);
    }
    if let Some(width) = args.max_width {
        command["max_width"] = json!(width);
    }
    if args.annotate {
        command["annotate"] = json!(true);
    }
    command
}

/// How often the CLI itself repeats a capture whose page changed under it.
const PAGE_CHANGE_RETRIES: u32 = 2;

/// Take a picture. That has no side effects, so it is repeated when the page
/// changed or the connection dropped meanwhile, and with a selector when the
/// app no longer knows a ref.
async fn capture(
    client: &ConnectorClient,
    resolved: &ResolvedConnection,
    pipeline: Pipeline,
    mut request: Value,
) -> Result<Value, ConnectorError> {
    // These plugins may have given the number to another element since.
    if names_ref(&request) && older_plugin(client).await?.is_some() {
        resolve_ref(client, resolved, &mut request).await?;
    }
    let mut reconnected = None;
    let mut page_changes = 0;
    loop {
        let current = reconnected.as_ref().unwrap_or(client);
        let answer = match pipeline {
            Pipeline::Protected => current
                .inspect("webview_screenshot", &request)
                .await
                .map_err(|error| ConnectorError::parse(&error)),
            Pipeline::Any => page_command(current, request.clone()).await,
        };
        let error = match answer {
            Ok(report) => return Ok(report),
            Err(error) => error,
        };
        if !current.is_connected() {
            if reconnected.is_some() {
                return Err(connection_dropped(&format!(
                    "dropped twice during the screenshot ({error}). The app may have quit; plugins up to 0.17.12 also close the connection over a very large image, which --max-width makes smaller"
                )));
            }
            let again = connect(resolved).await.map_err(|failure| {
                connection_dropped(&format!(
                    "dropped during the screenshot and could not be restored: {failure}"
                ))
            })?;
            reconnected = Some(again);
        } else if error.code() == "ref_not_cached" && names_ref(&request) {
            resolve_ref(current, resolved, &mut request).await?;
        } else if page_changes < PAGE_CHANGE_RETRIES && page_changed(&error) {
            page_changes += 1;
            tokio::time::sleep(Duration::from_millis(300 * u64::from(page_changes + 1))).await;
        } else {
            return Err(error);
        }
    }
}

fn connection_dropped(what: &str) -> ConnectorError {
    let message = format!("the connection to the app {what}");
    ConnectorError::parse(&failure("connection_failed", "screenshot", &message).to_string())
}

/// A failure of the CLI's own in the shape of the app's screenshot errors, so
/// `Error: {...}` reads the same for all of them.
fn failure(code: &str, stage: &str, message: &str) -> Value {
    json!({ "code": code, "stage": stage, "message": message })
}

fn names_ref(request: &Value) -> bool {
    let selector = request["selector"].as_str();
    selector.is_some_and(|selector| parse_ref(selector).is_some())
}

/// Replace the request's ref by a selector for the element that was stored
/// with it.
async fn resolve_ref(
    client: &ConnectorClient,
    resolved: &ResolvedConnection,
    request: &mut Value,
) -> Result<(), ConnectorError> {
    let refs = crate::snapshot::stored_refs(resolved, window_id());
    let target = request["selector"].as_str().unwrap_or_default();
    request["selector"] = json!(selector_of_ref(client, &refs, target).await?);
    Ok(())
}

/// What the labels in a picture by a plugin up to 0.17.12 mean. It draws the
/// numbers of its newest snapshot, which another program may have taken, and
/// each on the first element that has ever had it. A label that is not on the
/// element listed for it means nothing.
pub(super) async fn label_refs(
    client: &ConnectorClient,
    window_id: &str,
    picture: &Value,
) -> RefMap {
    // Newer plugins never give a number to another element. They also name the
    // refs without a label.
    let labels = picture["annotations"].as_array();
    let Some(labels) = labels.filter(|_| picture["notAnnotated"].is_null()) else {
        return RefMap::new();
    };
    let ids: Vec<&str> = labels
        .iter()
        .map(|label| label["ref"].as_str().unwrap_or_default())
        .collect();
    let (refs, places, reason) = match find_refs(client, window_id, &ids).await {
        Ok((refs, places)) => (refs, places, String::new()),
        Err(error) => (RefMap::new(), Value::Null, format!(" ({error})")),
    };

    let mut unsure = Vec::new();
    let mut shown = RefMap::new();
    for (index, id) in ids.into_iter().enumerate() {
        let on_it = same_place(&places[index], &labels[index]["rectCssPx"]);
        let entry = refs.get(id).filter(|_| on_it).cloned();
        if entry.is_none() {
            unsure.push(format!("@{id}"));
        }
        shown.insert(id.to_string(), entry.unwrap_or_else(RefEntry::unknown));
    }
    if !unsure.is_empty() {
        eprintln!(
            "warning: {} may be drawn on other elements than `annotations` says{reason}. Take a new snapshot before you use them. A tauri-plugin-connector newer than 0.17.12 draws each label on its element",
            unsure.join(", ")
        );
    }
    shown
}

/// The refs of the app's newest snapshot, and for each of `ids` the place of
/// its element in the window.
async fn find_refs(
    client: &ConnectorClient,
    window_id: &str,
    ids: &[&str],
) -> Result<(RefMap, Value), ConnectorError> {
    const PLACE_JS: &str =
        "const {x, y, width, height} = el.getBoundingClientRect(); return {x, y, width, height};";
    let command = json!({ "type": "get_cached_dom", "window_id": window_id });
    let refs = ref_table(&page_command(client, command).await?["refs"]);
    let places = ids.iter().map(|id| {
        let script = build_resolve_and_act_script(&format!("@{id}"), &refs, PLACE_JS);
        script.unwrap_or_else(|_| "null".to_string())
    });
    let script = format!("[{}]", places.collect::<Vec<_>>().join(","));
    let command = json!({ "type": "execute_js", "script": script, "window_id": window_id, "read_only": true });
    let places = page_command(client, command).await?;
    Ok((refs, places))
}

fn same_place(a: &Value, b: &Value) -> bool {
    ["x", "y", "width", "height"].iter().all(|side| {
        let both = a[side].as_f64().zip(b[side].as_f64());
        both.is_some_and(|(a, b)| (a - b).abs() < 1.0)
    })
}

/// Whether the page changed or reloaded under the capture. Plugins since
/// 0.17.6 repeat it themselves and report their `attempts`; more of the same
/// would only multiply them.
fn page_changed(error: &ConnectorError) -> bool {
    let report: Value = serde_json::from_str(&error.to_string()).unwrap_or_default();
    let repeated = !report["attempts"].is_null()
        || error
            .outcome()
            .is_some_and(|outcome| !outcome.data["attempts"].is_null());
    !repeated
        && matches!(
            error.code(),
            "capture_context_changed" | "page_navigating" | "page_not_ready"
        )
}

/// Whether a failed protected capture says that this host cannot serve one:
/// no token, an older plugin, no native capture. The legacy renderer may work
/// then. About the request, the page, the window or the connection it would
/// fail the same way, or show a stale frame.
fn pipeline_unavailable(error: &ConnectorError) -> bool {
    !matches!(
        error.code(),
        "invalid_arguments"
            | "app_identity_mismatch"
            | "connection_failed"
            | "outcome_unknown"
            | "response_too_large"
            | "resource_busy"
            | "screen_locked"
            | "window_not_found"
            | "window_not_visible"
            | "window_not_ready"
            | "bridge_not_connected"
            | "origin_not_injected"
            | "page_loading"
            | "page_not_ready"
            | "page_navigating"
            | "capture_context_changed"
    )
}

/// The file to write and the image format it is meant to hold.
#[derive(Debug, PartialEq)]
struct ImageFile {
    path: PathBuf,
    format: &'static str,
    /// The CLI chose the file name, so it may still change the extension.
    generated: bool,
}

impl ImageFile {
    /// The app sent another format than it was asked for.
    fn now_contains(&mut self, format: &'static str) {
        if self.generated {
            self.path.set_extension(extension(format));
        } else {
            eprintln!(
                "warning: the app sent a {format} image; {} contains that, whatever its name says",
                self.path.display()
            );
        }
        self.format = format;
    }
}

/// `[path]` is a file when it ends in an image extension, which then decides
/// the format, and otherwise a folder. Without it the file goes to
/// `--output-dir` or to `default_dir`.
fn plan_file(args: &ScreenshotArgs, app: &str, default_dir: &Path) -> Result<ImageFile, String> {
    let asked = args.format.as_deref().and_then(format_named);
    let folder = match args.output.as_deref() {
        Some(output) => {
            let path = PathBuf::from(output);
            let folder = output.ends_with(std::path::is_separator) || path.is_dir();
            let by_name = if folder { None } else { file_format(&path)? };
            if let Some(format) = by_name {
                if let Some(asked) = asked.filter(|asked| *asked != format) {
                    eprintln!(
                        "warning: {output} will hold a {format} image, not {asked}: the file extension decides"
                    );
                }
                return Ok(ImageFile {
                    path,
                    format,
                    generated: false,
                });
            }
            path
        }
        None => args
            .output_dir
            .clone()
            .unwrap_or_else(|| default_dir.to_path_buf()),
    };
    let format = asked.unwrap_or("png");
    let subject = args
        .selector
        .as_deref()
        .or(args.inspection.target.as_deref());
    let name = generated_name(app, subject, args.name_hint.as_deref(), format);
    Ok(ImageFile {
        path: folder.join(name),
        format,
        generated: true,
    })
}

fn format_named(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "png" => Some("png"),
        "jpeg" | "jpg" => Some("jpeg"),
        "webp" => Some("webp"),
        _ => None,
    }
}

/// The format a file name promises, `None` when it names no image.
fn file_format(path: &Path) -> Result<Option<&'static str>, String> {
    let extension = path.extension().and_then(|extension| extension.to_str());
    let extension = extension.unwrap_or_default().to_ascii_lowercase();
    match extension.as_str() {
        "gif" | "bmp" | "tif" | "tiff" | "heic" | "avif" => Err(format!(
            "invalid_arguments: cannot write a .{extension} file; use .png, .jpg or .webp"
        )),
        name => Ok(format_named(name)),
    }
}

fn extension(format: &str) -> &'static str {
    match format {
        "jpeg" => "jpg",
        "webp" => "webp",
        _ => "png",
    }
}

/// What the bytes are, whatever the app calls them: a WebKit canvas answers a
/// request for WebP with a PNG.
fn image_format(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpeg"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        _ => None,
    }
}

fn generated_name(app: &str, subject: Option<&str>, hint: Option<&str>, format: &str) -> String {
    let kind = if subject.is_some() { "element" } else { "full" };
    let hint = hint.or(subject).map(slug).filter(|hint| !hint.is_empty());
    format!(
        "{}-{app}-{}-{kind}-{}-{}.{}",
        now_ms(),
        slug(window_id()),
        hint.as_deref().unwrap_or(kind),
        short_id(),
        extension(format)
    )
}

fn app_label(resolved: &ResolvedConnection) -> String {
    let instance = resolved.instance.as_ref();
    let identity = resolved.identity.as_ref();
    let name = instance
        .and_then(|i| i.app_name.as_deref())
        .or_else(|| identity.and_then(|i| i.app_name.as_deref()))
        .or_else(|| instance.and_then(|i| i.app_id.as_deref()))
        .or_else(|| identity.map(|i| i.app_id.as_str()));
    let label = name.map(slug).filter(|label| !label.is_empty());
    label.unwrap_or_else(|| "app".to_string())
}

/// Where all instances of the app keep their artifacts. An instance that
/// started beside a running one has `<root>/instances/<pid>` for the rest
/// (`INSTANCES` in `plugin/src/state.rs`), and that is deleted some runs later.
fn artifacts_dir(resolved: &ResolvedConnection) -> PathBuf {
    let own = app_dir(resolved).unwrap_or_else(|| std::env::temp_dir().join("tauri-connector"));
    let instances = own.parent().filter(|dir| dir.ends_with("instances"));
    let root = instances.and_then(Path::parent).unwrap_or(&own);
    root.join("artifacts")
}

fn screenshots_dir(resolved: &ResolvedConnection) -> PathBuf {
    artifacts_dir(resolved).join("screenshots")
}

/// Take the image out of a report. An empty one is none: a page canvas
/// without a size encodes to nothing.
fn take_image(report: &mut Value) -> Result<Option<Vec<u8>>, String> {
    let data = report
        .as_object_mut()
        .and_then(|report| report.remove("base64"));
    let data = data.as_ref().and_then(Value::as_str);
    let bytes = data
        .map(|data| base64::engine::general_purpose::STANDARD.decode(data))
        .transpose()
        .map_err(|error| format!("the app sent an image that is not valid base64: {error}"))?;
    Ok(bytes.filter(|bytes| !bytes.is_empty()))
}

/// Where an image was written.
struct SavedFile {
    /// Absolute: the app, which looks for listed files, has another working
    /// directory.
    path: PathBuf,
    requested: PathBuf,
    renamed: bool,
    overwrote: bool,
}

/// Write the image to `requested`, or beside it under a new name when that
/// file exists and must stay.
fn save(requested: &Path, bytes: &[u8], overwrite: bool) -> Result<SavedFile, String> {
    let failed = |path: &Path, error: std::io::Error| {
        let message = format!("cannot write {}: {error}", path.display());
        let mut report = failure("export_failed", "export", &message);
        report["path"] = json!(path.to_string_lossy());
        report.to_string()
    };
    if let Some(parent) = requested.parent() {
        std::fs::create_dir_all(parent).map_err(|error| failed(parent, error))?;
    }
    let saved = |path: PathBuf, renamed, overwrote| SavedFile {
        path: std::path::absolute(&path).unwrap_or(path),
        requested: requested.to_path_buf(),
        renamed,
        overwrote,
    };
    if overwrite {
        let existed = requested.exists();
        std::fs::write(requested, bytes).map_err(|error| failed(requested, error))?;
        return Ok(saved(requested.to_path_buf(), false, existed));
    }
    let mut path = requested.to_path_buf();
    let mut file = loop {
        match std::fs::File::create_new(&path) {
            Ok(file) => break file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                path = sibling(requested);
            }
            Err(error) => return Err(failed(&path, error)),
        }
    };
    file.write_all(bytes)
        .map_err(|error| failed(&path, error))?;
    let renamed = path != requested;
    if renamed {
        eprintln!(
            "Requested path existed; saved unique screenshot to {}",
            path.display()
        );
    }
    Ok(saved(path, renamed, false))
}

fn sibling(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = path.extension().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{stem}-{}.{extension}", short_id()))
}

/// What a screenshot shows and how it was taken.
struct Subject<'a> {
    selector: Option<&'a str>,
    target: Option<&'a str>,
    pipeline: Pipeline,
}

impl Subject<'_> {
    fn source(&self) -> &'static str {
        if self.selector.is_some() {
            "selector"
        } else if self.target.is_some() {
            "target"
        } else if self.pipeline == Pipeline::Protected {
            "viewport"
        } else {
            "full_window"
        }
    }
}

/// Describe the saved file and add that to the app's artifact manifest.
/// `artifactId` is the id `artifacts` knows the file by; the app's own id for
/// a capture it still holds in memory is `protectedArtifactId`.
fn record(
    resolved: &ResolvedConnection,
    report: &Value,
    saved: &SavedFile,
    bytes: &[u8],
    format: &str,
    subject: &Subject,
) -> Value {
    let stem = saved.path.file_stem().unwrap_or_default().to_string_lossy();
    let artifact_id = format!("shot_{stem}");
    let created_at = now_ms();
    let whole = subject.selector.is_none() && subject.target.is_none();
    let reported = |key: &str| report.get(key).cloned().unwrap_or(Value::Null);
    let target = subject.target.map(serde_json::from_str::<Value>);
    let artifact = json!({
        "artifactId": artifact_id,
        "id": artifact_id,
        "kind": "screenshot",
        "captureKind": if whole { "full" } else { "element" },
        "path": saved.path.to_string_lossy(),
        "requestedPath": saved.requested.to_string_lossy(),
        "resolvedFromCollision": saved.renamed,
        "overwrote": saved.overwrote,
        "sha256": sha256_hex(bytes),
        "bytes": bytes.len(),
        "width": image_size(report, "width"),
        "height": image_size(report, "height"),
        "format": format,
        "createdAt": created_at,
        "createdAtMs": created_at,
        "source": subject.source(),
        "selector": subject.selector,
        "target": target.and_then(Result::ok),
        "windowId": window_id(),
        "annotated": report["annotated"] == json!(true),
        "annotations": reported("annotations"),
        "snapshotId": report.get("snapshotId").cloned().or_else(|| latest_ref_cache_snapshot_id(resolved)),
        "refsPath": report.get("refsPath").cloned().or_else(|| latest_ref_cache_path(resolved)),
        "rectCssPx": reported("rectCssPx"),
        "devicePixelRatio": report.get("devicePixelRatio").or_else(|| report.pointer("/viewport/devicePixelRatio")),
        "captureSource": reported("captureSource"),
        "protectedArtifactId": reported("artifactId"),
        "downscale": reported("downscale"),
        "fallback": reported("fallback"),
        "viewportCrop": reported("viewportCrop"),
    });
    // The image is saved; not being listed is no reason to fail.
    if let Err(error) = append_to_manifest(&artifacts_dir(resolved), &artifact) {
        eprintln!("warning: `artifacts list` will not show this file: {error}");
    }
    artifact
}

/// The image's width or height, wherever the pipeline reports it.
fn image_size(report: &Value, side: &str) -> u64 {
    let nested = report["image"][format!("{side}Px")].as_u64();
    nested.or(report[side].as_u64()).unwrap_or(0)
}

fn append_to_manifest(dir: &Path, artifact: &Value) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // `artifacts prune` replaces the list under this lock, and an entry added
    // to the old one would be gone. A drive without locks still gets the entry.
    let _lock = crate::snapshot::lock_file(&dir.join("manifest.lock"))?;
    let mut manifest = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("manifest.jsonl"))?;
    // One write, so that lines of parallel commands do not mix.
    manifest.write_all(format!("{artifact}\n").as_bytes())
}

/// What `screenshot` prints, the same for every flag: the file first, then
/// everything else the app reported.
fn screenshot_output(mut report: Value, saved: &SavedFile, artifact: Value) -> Value {
    let path = saved.path.to_string_lossy();
    let mut out = json!({
        "path": path,
        "exportedPath": path,
        "requestedPath": saved.requested.to_string_lossy(),
        "resolvedFromCollision": saved.renamed,
        "overwrote": saved.overwrote,
        "sha256": artifact["sha256"],
        "width": artifact["width"],
        "height": artifact["height"],
        "sizeKb": artifact["bytes"].as_u64().unwrap_or(0) / 1024,
        "artifact": artifact,
    });
    if let (Some(out), Some(report)) = (out.as_object_mut(), report.as_object_mut()) {
        for (key, value) in std::mem::take(report) {
            out.entry(key).or_insert(value);
        }
    }
    ensure_viewport_crop(&mut out);
    out
}

/// An artifact's id as it is, and a file's name as its absolute path: the app
/// has another working directory.
pub(super) fn artifact_name(given: &str) -> String {
    let path = std::path::absolute(given).ok();
    match path.filter(|path| path.is_file()) {
        Some(path) => path.to_string_lossy().into_owned(),
        None => given.to_owned(),
    }
}

/// `artifacts show`: what is known about an artifact, and the file it is in.
/// A protected capture lives in the app's memory; `save` writes it to a file.
pub async fn artifact_show(
    client: &ConnectorClient,
    resolved: &ResolvedConnection,
    artifact: &str,
    save_image: bool,
) -> Result<(), String> {
    let args = json!({ "artifactId": artifact, "includeImage": save_image });
    if !connector_client::inspection::protected_artifact_request("artifact_read", &args) {
        let command = json!({ "type": "artifact_read", "artifact": artifact_name(artifact) });
        let mut result = client.send(command).await?;
        drop_image(Some(&mut result));
        return print_json_result(Ok(result));
    }
    let mut report = client.inspect("artifact_read", &args).await?;
    if let Some(bytes) = take_image(&mut report)? {
        let format = image_format(&bytes).unwrap_or("png");
        let name = generated_name(&app_label(resolved), None, Some("artifact"), format);
        let saved = save(&screenshots_dir(resolved).join(name), &bytes, false)?;
        report["path"] = json!(saved.path.to_string_lossy());
        report["bytes"] = json!(bytes.len());
    } else if !save_image {
        eprintln!("This capture is only in the app's memory; --save writes it to a file");
    }
    print_json_result(Ok(report))
}

/// Take the image out of a report that is about to be printed: it is also in
/// the file the report names, and would flood the reader's context.
pub(super) fn drop_image(report: Option<&mut Value>) {
    if let Some(Value::Object(report)) = report {
        report.remove("base64");
    }
}

/// `viewportCrop` sits at the top level of every screenshot output. A
/// plugin that predates per-source reports gets one derived from
/// `geometry.cropPx`, else `{basis:"not_reported"}`.
fn ensure_viewport_crop(out: &mut Value) {
    let reported = out
        .get("viewportCrop")
        .filter(|v| v.is_object())
        .or_else(|| {
            out.pointer("/artifact/viewportCrop")
                .filter(|v| v.is_object())
        })
        .cloned();
    let crop = reported.unwrap_or_else(|| {
        match out.pointer("/geometry/cropPx").and_then(Value::as_array) {
            Some(rect) if rect.len() == 4 => {
                let n = |i: usize| rect[i].as_f64().unwrap_or(0.0);
                let width = out["width"].as_f64().unwrap_or(n(2));
                json!({
                    "cropped": false,
                    "basis": "css_viewport",
                    "rectPx": {"x": n(0), "y": n(1), "width": n(2), "height": n(3)},
                    "windowPx": {"width": width.max(n(2)), "height": out["height"].as_f64().unwrap_or(n(3)).max(n(3))},
                })
            }
            _ => json!({"basis": "not_reported"}),
        }
    });
    out["viewportCrop"] = crop;
}

/// Describe a plugin-side capture retake, e.g. a uniform window capture that
/// was replaced by the WebView's own snapshot.
fn screenshot_fallback_note(fallback: Option<&Value>) -> Option<String> {
    let fallback = fallback.filter(|v| v.is_object())?;
    let text = |key: &str| fallback.get(key).and_then(Value::as_str).unwrap_or("?");
    let reason = text("reason");
    Some(match text("outcome") {
        "used" => format!(
            "{} capture was {reason}; used {} instead",
            text("from"),
            text("to")
        ),
        "also_uniform" => format!(
            "{} capture was {reason}; {} retake was also uniform",
            text("from"),
            text("to")
        ),
        _ => format!(
            "{} capture was {reason}; {} retake failed: {}",
            text("from"),
            text("to"),
            text("error")
        ),
    })
}

fn latest_ref_cache_snapshot_id(resolved: &ResolvedConnection) -> Option<Value> {
    crate::snapshot::load_ref_cache_full(resolved, window_id())
        .ok()
        .flatten()
        .and_then(|cache| cache.snapshot_id)
        .map(Value::String)
}

fn latest_ref_cache_path(resolved: &ResolvedConnection) -> Option<Value> {
    let path = crate::snapshot::ref_cache_path(resolved, window_id());
    if path.exists() {
        Some(Value::String(path.to_string_lossy().to_string()))
    } else {
        None
    }
}

fn slug(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(48).collect()
}

/// Eight hex digits for a file name. The clock alone repeats for files named
/// in the same tick.
fn short_id() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_nanos());
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut id = sha256_hex(format!("{nanos} {} {count}", std::process::id()).as_bytes());
    id.truncate(8);
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Commands, PageCommand};
    use clap::Parser;

    fn plan(flags: &[&str]) -> Result<ImageFile, String> {
        let command = ["tauri-connector", "screenshot"];
        let cli = Cli::try_parse_from(command.iter().chain(flags)).unwrap();
        let Commands::Page(PageCommand::Screenshot(args)) = cli.command else {
            panic!("not a screenshot")
        };
        plan_file(&args, "app", Path::new("default"))
    }

    #[test]
    fn an_output_with_an_image_extension_is_the_file_and_names_the_format() {
        for (flags, format) in [
            (&["shot.png"][..], "png"),
            (&["shot.jpg"], "jpeg"),
            (&["shot.JPEG"], "jpeg"),
            (&["release-1.2/shot.webp"], "webp"),
            // Saved under the wrong extension, other tools would misread it.
            (&["shot.jpg", "--format", "png"], "jpeg"),
        ] {
            let file = plan(flags).unwrap();
            assert_eq!(file.path, Path::new(flags[0]), "{flags:?}");
            assert_eq!((file.format, file.generated), (format, false), "{flags:?}");
        }
        let error = plan(&["shot.gif"]).unwrap_err();
        assert!(error.starts_with("invalid_arguments"), "{error}");
    }

    #[test]
    fn any_other_output_is_a_folder() {
        for (flags, folder, name) in [
            (&[][..], "default", "-full-full-"),
            (&["shots"], "shots", "-full-full-"),
            (&["release-1.2"], "release-1.2", "-full-full-"),
            (&["shot.png/"], "shot.png", "-full-full-"),
            (&["--output-dir", "shots"], "shots", "-full-full-"),
            (
                &["--name-hint", "Login Page"],
                "default",
                "-full-login-page-",
            ),
            (&["--selector", "#save"], "default", "-element-save-"),
            (&["--target", "{}"], "default", "-element-element-"),
        ] {
            let file = plan(flags).unwrap();
            assert_eq!(file.path.parent(), Some(Path::new(folder)), "{flags:?}");
            let path = file.path.to_str().unwrap();
            assert!(path.contains(name) && path.ends_with(".png"), "{path}");
        }
        for (format, extension) in [("jpeg", "jpg"), ("JPG", "jpg"), ("webp", "webp")] {
            let file = plan(&["--format", format]).unwrap();
            assert_eq!(file.path.extension().unwrap(), extension);
        }
    }

    #[test]
    fn files_named_at_the_same_moment_differ() {
        let names: std::collections::HashSet<String> = (0..200).map(|_| short_id()).collect();
        assert_eq!(names.len(), 200);
        assert!(names.iter().all(|name| name.len() == 8));
    }

    #[test]
    fn only_a_host_that_cannot_serve_a_protected_capture_gets_the_old_renderer() {
        for (error, falls_back) in [
            (r#"{"code":"unauthorized","message":"x"}"#, true),
            ("capability_unavailable: no backend", true),
            (r#"Error: {"code":"protocol_mismatch"}"#, true),
            (r#"{"code":"capture_failed","message":"no backend"}"#, true),
            (r#"{"code":"invalid_arguments","message":"quality"}"#, false),
            (r#"{"code":"window_not_visible","message":"x"}"#, false),
            (r#"{"code":"screen_locked","message":"unlock"}"#, false),
            ("Screenshot failed: screen_locked: unlock", false),
            (r#"{"code":"capture_context_changed","message":"x"}"#, false),
            (r#"{"code":"resource_busy","message":"held"}"#, false),
            (r#"{"code":"bridge_not_connected","message":"x"}"#, false),
            ("outcome_unknown: deadline", false),
            ("app_identity_mismatch: restarted", false),
            // Older plugins put more text in front of the code.
            (
                "Screenshot failed: not_dispatched: window_not_visible: the page did not answer",
                false,
            ),
            (
                "Screenshot failed: not_dispatched: page_navigating: retry",
                false,
            ),
            (
                r#"{"code":"not_dispatched","message":"not_dispatched: Target document is navigating"}"#,
                false,
            ),
        ] {
            let parsed = ConnectorError::parse(error);
            assert_eq!(pipeline_unavailable(&parsed), falls_back, "{error}");
        }
    }

    #[test]
    fn a_page_change_is_repeated_unless_the_app_did_that() {
        for (error, repeats) in [
            (r#"{"code":"capture_context_changed","message":"x"}"#, true),
            (r#"{"code":"page_navigating","message":"x"}"#, true),
            (
                r#"{"code":"not_dispatched","message":"not_dispatched: Target document is navigating"}"#,
                true,
            ),
            (
                r#"{"code":"capture_context_changed","message":"x","attempts":3}"#,
                false,
            ),
            (r#"{"code":"window_not_visible","message":"x"}"#, false),
            ("outcome_unknown: Request timeout (requestId: r)", false),
        ] {
            let parsed = ConnectorError::parse(error);
            assert_eq!(page_changed(&parsed), repeats, "{error}");
        }
    }

    #[test]
    fn viewport_crop_is_lifted_or_derived_never_missing() {
        let crop = json!({"cropped":true,"basis":"css_viewport","rectPx":{"x":0,"y":84,"width":10,"height":10},"windowPx":{"width":10,"height":94}});
        let mut reported = json!({"viewportCrop": crop.clone()});
        ensure_viewport_crop(&mut reported);
        assert_eq!(reported["viewportCrop"], crop);
        let mut legacy = json!({"artifact": {"viewportCrop": crop.clone()}});
        ensure_viewport_crop(&mut legacy);
        assert_eq!(legacy["viewportCrop"], crop);
        let mut geometry =
            json!({"geometry":{"cropPx":[0,0,2800,1736]},"width":2800,"height":1736});
        ensure_viewport_crop(&mut geometry);
        assert_eq!(geometry["viewportCrop"]["rectPx"]["width"], 2800.0);
        let mut unknown = json!({});
        ensure_viewport_crop(&mut unknown);
        assert_eq!(unknown["viewportCrop"]["basis"], "not_reported");
    }

    #[test]
    fn retakes_are_reported() {
        let used = json!({"from":"window_native","to":"webview_native","reason":"uniform_image","outcome":"used"});
        assert_eq!(
            screenshot_fallback_note(Some(&used)).unwrap(),
            "window_native capture was uniform_image; used webview_native instead"
        );
        let failed = json!({"from":"dom_rendering","to":"webview_native","reason":"uniform_image","outcome":"failed","error":"capture_timeout"});
        assert!(screenshot_fallback_note(Some(&failed))
            .unwrap()
            .ends_with("retake failed: capture_timeout"));
        assert!(screenshot_fallback_note(None).is_none());
        assert!(screenshot_fallback_note(Some(&Value::Null)).is_none());
    }
}
