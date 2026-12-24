//! The `webview_screenshot` inspection operation, and the images it keeps in
//! memory for the `artifact_*` operations.

use super::annotate::Refs;
use super::app::App;
use super::page::{Host, Target};
use super::pipeline::{Output, Progress, Request, Shot, capture};
use super::{CaptureError, CaptureSource, artifact_id, elapsed_stage, not_applicable_stage};
use crate::artifacts::save_screenshot_file;
use crate::workflow::budget::Reservation;
use crate::workflow::resources::{LEASE_QUEUE_WAIT, tool_resources};
use crate::{bridge::Bridge, state::PluginState};
use base64::Engine;
use connector_client::screen::{SCREEN_LOCKED, while_unlocked};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RETAINED_LIMIT: usize = 128;
const RETAINED_BYTES: usize = 32 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(300);

struct Artifact {
    generation: u64,
    until: Instant,
    metadata: Value,
    bytes: Arc<[u8]>,
    _reservation: Reservation,
}

pub struct ScreenshotService {
    artifacts: Arc<Mutex<HashMap<String, Artifact>>>,
}

impl Default for ScreenshotService {
    fn default() -> Self {
        Self::with_reap_interval(Duration::from_secs(30))
    }
}

impl ScreenshotService {
    fn with_reap_interval(interval: Duration) -> Self {
        let artifacts = Arc::new(Mutex::new(HashMap::<String, Artifact>::new()));
        let weak = Arc::downgrade(&artifacts);
        // Tauri constructs plugin state on its synchronous UI thread, where a
        // Tokio handle may not be entered. Use the application runtime directly.
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(store) = weak.upgrade() else {
                    break;
                };
                store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|_, entry| entry.until > Instant::now());
            }
        });
        Self { artifacts }
    }
}

fn error(code: &str, message: &str) -> Value {
    json!({"code":code,"message":message,"stage":"screenshot"})
}

impl ScreenshotService {
    #[allow(dead_code)] // Host shutdown/revocation hook; generation checks also gate every output.
    pub fn revoke_all(&self) {
        self.lock().clear();
    }
    fn revoke_generation(&self, generation: u64) {
        self.lock()
            .retain(|_, entry| entry.generation != generation);
    }

    /// The images that have not expired.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Artifact>> {
        let mut store = self
            .artifacts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store.retain(|_, entry| entry.until > Instant::now());
        store
    }

    /// Keeps an image for `artifact_read`. The newest one is what callers look
    /// at next, so the oldest ones make room for it.
    fn insert(
        &self,
        generation: u64,
        id: &str,
        mut metadata: Value,
        bytes: Arc<[u8]>,
        reserve: impl Fn(usize) -> Result<Reservation, Value>,
    ) -> Result<Value, Value> {
        let started = Instant::now();
        metadata["storage"] = json!("protected_memory");
        let until = SystemTime::now() + TTL;
        let until = until.duration_since(UNIX_EPOCH).unwrap_or_default();
        metadata["retainedUntil"] = json!(until.as_millis() as u64);
        let text = metadata.to_string().len();
        let charge = bytes.len() + text * 3 + 512;

        let mut store = self.lock();
        let reservation = loop {
            let held: usize = store.values().map(|entry| entry.bytes.len()).sum();
            let refusal = if store.len() < RETAINED_LIMIT && held + bytes.len() <= RETAINED_BYTES {
                match reserve(charge) {
                    Ok(reservation) => break reservation,
                    Err(refusal) => refusal,
                }
            } else {
                error("resource_busy", "The image is too large to be kept")
            };
            let oldest = store.iter().min_by_key(|(_, entry)| entry.until);
            let Some(oldest) = oldest.map(|(id, _)| id.clone()) else {
                return Err(refusal);
            };
            store.remove(&oldest);
        };
        metadata["timings"]["protectedMemoryStore"] = elapsed_stage(started);
        store.insert(
            id.into(),
            Artifact {
                generation,
                until: started + TTL,
                metadata: metadata.clone(),
                bytes,
                _reservation: reservation,
            },
        );
        Ok(metadata)
    }

    fn read(&self, id: &str, generation: u64) -> Result<(Value, Arc<[u8]>), Value> {
        let started = Instant::now();
        let store = self.lock();
        let entry = store
            .get(id)
            .filter(|entry| entry.generation == generation)
            .ok_or_else(|| {
                error(
                    "artifact_gone",
                    "Protected artifact is unavailable in this authorization domain",
                )
            })?;
        let mut metadata = entry.metadata.clone();
        let bytes = entry.bytes.clone();
        metadata["timings"]["protectedMemoryRead"] = elapsed_stage(started);
        Ok((metadata, bytes))
    }
}

/// A checked request.
struct Options {
    window_id: String,
    source: CaptureSource,
    /// A structured locator.
    target: Option<Value>,
    /// CSS, or `@eN`.
    selector: Option<String>,
    output: Output,
    timeout: Duration,
    bring_to_front: bool,
    annotate: bool,
    include_image: bool,
    save: bool,
    output_dir: Option<String>,
    name_hint: Option<String>,
}

impl Options {
    fn parse(args: &Value) -> Result<Self, Value> {
        const FIELDS: &[&str] = &[
            "authToken",
            "windowId",
            "source",
            "target",
            "selector",
            "redaction",
            "allowWindowPreparation",
            "bringToFront",
            "format",
            "quality",
            "maxWidth",
            "maxBytes",
            "save",
            "outputDir",
            "nameHint",
            "overwrite",
            "annotate",
            "includeImage",
            "timeoutMs",
        ];
        let invalid = |message: String| error("invalid_arguments", &message);
        let fields = args
            .as_object()
            .ok_or_else(|| invalid("Expected screenshot object".into()))?;
        if let Some(unknown) = fields.keys().find(|key| !FIELDS.contains(&key.as_str())) {
            return Err(invalid(format!("Unknown screenshot field '{unknown}'")));
        }
        let given = |key: &str| fields.get(key).filter(|value| !value.is_null());
        let text = |key: &str| {
            given(key)
                .map(|value| {
                    (value.as_str().filter(|text| !text.is_empty()))
                        .map(str::to_owned)
                        .ok_or_else(|| invalid(format!("{key} must be a non-empty string")))
                })
                .transpose()
        };
        let flag = |key: &str| {
            given(key)
                .map(|value| {
                    let flag = value.as_bool();
                    flag.ok_or_else(|| invalid(format!("{key} must be true or false")))
                })
                .transpose()
        };
        let number = |key: &str, most: u64| {
            given(key)
                .map(|value| {
                    let number = value.as_u64().filter(|n| (1..=most).contains(n));
                    let message = format!("{key} must be a whole number from 1 to {most}");
                    number.ok_or_else(|| invalid(message))
                })
                .transpose()
        };
        if given("allowWindowPreparation").is_some_and(|value| value != false) {
            return Err(error(
                "window_preparation_not_allowed",
                "Host passive capture policy does not allow window preparation",
            ));
        }
        if given("redaction").is_some_and(|value| value != "required") {
            return Err(error(
                "redaction_policy_not_allowed",
                "Host policy requires pixel redaction; no client downgrade is permitted",
            ));
        }
        // Released clients send it; every file gets a new name.
        flag("overwrite")?;
        let target = given("target").cloned();
        let selector = text("selector")?;
        if target.is_some() && selector.is_some() {
            return Err(invalid("target and selector are mutually exclusive".into()));
        }
        let source = given("source").cloned().unwrap_or(json!("auto"));
        Ok(Self {
            window_id: text("windowId")?.unwrap_or_else(|| "main".into()),
            source: serde_json::from_value(source).map_err(|_| {
                invalid(
                    "source must be auto, webview_native, window_native or dom_rendering".into(),
                )
            })?,
            target,
            selector,
            output: Output {
                max_width: number("maxWidth", u32::MAX.into())?.map(|width| width as u32),
                format: text("format")?
                    .map(super::known_format)
                    .transpose()
                    .map_err(invalid)?,
                quality: number("quality", 100)?.map(|quality| quality as u8),
                max_bytes: number("maxBytes", u64::MAX)?,
            },
            timeout: Duration::from_millis(number("timeoutMs", 30_000)?.unwrap_or(10_000)),
            bring_to_front: flag("bringToFront")?.unwrap_or(false),
            annotate: flag("annotate")?.unwrap_or(false),
            include_image: flag("includeImage")?.unwrap_or(true),
            save: flag("save")?.unwrap_or(false),
            output_dir: text("outputDir")?,
            name_hint: text("nameHint")?,
        })
    }
}

pub async fn handle(
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Result<Value, Value> {
    let generation = state.workflow.inspection_authorize(args)?;
    let options = Options::parse(args)?;
    let work = async {
        let app = app.ok_or_else(|| {
            error(
                "app_unavailable",
                "Native application handle is unavailable",
            )
        })?;
        // A concurrent eval or capture holds the window; queue behind it
        // before the capture deadline starts, so a long eval ends as
        // `resource_busy` (retry later) rather than a capture timeout.
        let _lease = state
            .workflow
            .resources
            .acquire_within(tool_resources("webview_screenshot", args), LEASE_QUEUE_WAIT)
            .await?;
        let deadline = tokio::time::Instant::now() + options.timeout;
        let host = App {
            app,
            bridge,
            window_id: &options.window_id,
        };
        if options.bring_to_front {
            let window = host.window().map_err(|error| error.to_value())?;
            let _ = crate::handlers::bring_window_to_front(&window).await;
        }
        let window = host.client_area().await;
        shoot(&options, &host, window, deadline, generation, bridge, state).await
    };
    // On the heap: the future of every command has room for the largest one.
    while_unlocked(Box::pin(work))
        .await
        .map_err(|note| error(SCREEN_LOCKED, note))?
}

async fn shoot(
    options: &Options,
    host: &impl Host,
    window: Option<(u32, u32)>,
    deadline: tokio::time::Instant,
    generation: u64,
    bridge: &Bridge,
    state: &PluginState,
) -> Result<Value, Value> {
    let window_id = &options.window_id;
    let failed = |error: CaptureError| error.to_value();
    let target = match (&options.target, &options.selector) {
        (Some(locator), _) => Target::Locator(locator.clone()),
        (None, Some(selector)) => Target::by_selector(state, window_id, selector)
            .await
            .map_err(failed)?,
        (None, None) => Target::Viewport,
    };
    let refs = if options.annotate {
        let refs = Refs::load(window_id, deadline, bridge, state);
        Some(refs.await.map_err(failed)?)
    } else {
        None
    };
    let request = Request {
        source: options.source,
        target,
        labels: refs.as_ref().map(Refs::question),
        output: options.output.clone(),
        context: None,
        window,
        deadline,
        page_deadline: deadline,
    };
    let shot = capture(host, &request, &mut Progress::default())
        .await
        .map_err(failed)?;
    if !state.workflow.inspection_authorized(generation) {
        return Err(error("unauthorized", "Screenshot authorization revoked"));
    }
    let result = keep(&shot, options, refs.as_ref(), generation, state).await;
    if !state.workflow.inspection_authorized(generation) {
        state.screenshot.revoke_generation(generation);
        return Err(error("unauthorized", "Screenshot authorization revoked"));
    }
    Ok(result)
}

/// Stores the image where the caller wants it, and describes it.
async fn keep(
    shot: &Shot,
    options: &Options,
    refs: Option<&Refs>,
    generation: u64,
    state: &PluginState,
) -> Value {
    let image = &shot.image;
    let mut metadata = shot.report();
    let id = artifact_id(&shot.context);
    metadata["artifactId"] = json!(id);
    metadata["timings"]["diskSave"] = not_applicable_stage("not_requested");
    let stored = state.screenshot.insert(
        generation,
        &id,
        metadata.clone(),
        image.bytes.as_slice().into(),
        |bytes| state.workflow.reserve_inspection_memory(bytes),
    );
    let mut result = stored.unwrap_or_else(|warning| {
        metadata["artifactId"] = Value::Null;
        metadata["warning"] = warning;
        metadata
    });
    if let Some(refs) = refs {
        refs.report(shot, &mut result);
    }
    if options.save {
        let started = Instant::now();
        let mut report = json!({
            "mimeType": image.mime_type, "width": image.width, "height": image.height,
            "rectCssPx": shot.look.target,
            "devicePixelRatio": shot.look.viewport.device_pixel_ratio,
        });
        for key in ["annotated", "annotations", "snapshotId", "refsPath"] {
            if let Some(value) = result.get(key) {
                report[key] = value.clone();
            }
        }
        let locator = options.target.as_ref().map(Value::to_string);
        let saved = save_screenshot_file(
            &image.bytes,
            &report,
            options.output_dir.as_deref(),
            options.name_hint.as_deref(),
            options.selector.as_deref().or(locator.as_deref()),
            &options.window_id,
            state,
        )
        .await;
        match saved {
            Ok(artifact) => {
                result["artifact"] = artifact;
                result["timings"]["diskSave"] = elapsed_stage(started);
            }
            Err(message) => {
                result["saveWarning"] = json!({"code": "artifact_save_failed", "message": message});
            }
        }
    }
    if options.include_image {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&image.bytes);
        result["base64"] = json!(encoded);
        result["mimeType"] = json!(image.mime_type);
    }
    result
}

pub fn artifact_handle(operation: &str, args: &Value, state: &PluginState) -> Result<Value, Value> {
    let generation = state.workflow.inspection_authorize(args)?;
    let result = match operation {
        "artifact_read" => {
            let id = args
                .get("artifactId")
                .and_then(Value::as_str)
                .ok_or_else(|| error("invalid_arguments", "artifactId is required"))?;
            let (mut metadata, bytes) = state.screenshot.read(id, generation)?;
            if args.get("includeImage") != Some(&json!(false)) {
                metadata["base64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
                metadata["mimeType"] = metadata
                    .pointer("/image/mimeType")
                    .cloned()
                    .unwrap_or(json!("image/png"));
            }
            metadata
        }
        "artifact_list" => {
            let store = state.screenshot.lock();
            json!({"artifacts":store.values().filter(|entry|entry.generation==generation).map(|entry|entry.metadata.clone()).collect::<Vec<_>>()})
        }
        "artifact_compare" => {
            let baseline = args
                .get("baselineId")
                .and_then(Value::as_str)
                .ok_or_else(|| error("invalid_arguments", "baselineId is required"))?;
            let current = args
                .get("currentId")
                .and_then(Value::as_str)
                .ok_or_else(|| error("invalid_arguments", "currentId is required"))?;
            let (first, a) = state.screenshot.read(baseline, generation)?;
            let (second, b) = state.screenshot.read(current, generation)?;
            let compatible = [
                "/captureSource",
                "/context/appInstanceId",
                "/context/windowInstanceId",
                "/image",
                "/redaction/policyVersion",
                "/redaction/maskedRegions",
                "/redaction/maskFingerprint",
                "/geometry",
            ]
            .iter()
            .all(|path| first.pointer(path) == second.pointer(path));
            json!({"comparable":compatible,"method":"encoded_byte_equality","equal":compatible.then_some(a==b),
                "reason":if compatible {"same_capture_contract"}else{"capture_contract_changed"}})
        }
        "artifact_prune" => {
            let mut store = state
                .screenshot
                .artifacts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let pruned = store
                .values()
                .filter(|entry| entry.generation == generation && entry.until <= Instant::now())
                .count();
            store.retain(|_, entry| entry.until > Instant::now());
            json!({"pruned":pruned,"policy":"expired_only"})
        }
        _ => {
            return Err(error(
                "unknown_operation",
                "Unknown protected artifact operation",
            ));
        }
    };
    if !state.workflow.inspection_authorized(generation) {
        return Err(error("unauthorized", "Artifact authorization revoked"));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::fake::Fake;
    use super::*;
    use crate::workflow::budget::MemoryBudget;

    fn insert(
        service: &ScreenshotService,
        budget: &MemoryBudget,
        id: &str,
        size: usize,
    ) -> Result<Value, Value> {
        let metadata = json!({"artifactId": id, "capturedAt": 1234});
        service.insert(7, id, metadata, vec![1; size].into(), |bytes| {
            let reserved = budget.try_reserve(bytes);
            reserved.map_err(|error| json!({"code": error.code}))
        })
    }

    #[test]
    fn a_full_store_drops_its_oldest_images_and_only_answers_its_own_generation() {
        let service = ScreenshotService::default();
        let budget = MemoryBudget::default();
        for n in 0..=RETAINED_LIMIT {
            insert(&service, &budget, &format!("artifact-{n}"), 3).unwrap();
        }
        assert_eq!(
            service.read("artifact-0", 7).unwrap_err()["code"],
            "artifact_gone"
        );
        assert!(service.read("artifact-1", 7).is_ok());
        assert!(
            service
                .read(&format!("artifact-{RETAINED_LIMIT}"), 7)
                .is_ok()
        );
        assert!(service.read("artifact-1", 8).is_err());
        assert!(service.read("../../private-file", 7).is_err());

        // One large image takes the place of many small ones.
        insert(&service, &budget, "large", RETAINED_BYTES - 6).unwrap();
        assert_eq!(service.lock().len(), 3);
        service.revoke_all();
        assert!(service.read("large", 7).is_err());
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn images_make_room_in_the_memory_shared_with_workflows() {
        let service = ScreenshotService::default();
        let budget = MemoryBudget::new(5000);
        for id in ["a", "b", "c"] {
            insert(&service, &budget, id, 1500).unwrap();
        }
        assert!(service.read("a", 7).is_err());
        assert!(service.read("b", 7).is_ok() && service.read("c", 7).is_ok());
        let refused = insert(&service, &budget, "d", 9000).unwrap_err();
        assert_eq!(refused["code"], "resource_busy");
    }

    /// Lets an image expire now.
    fn expire(service: &ScreenshotService, id: &str) {
        let mut store = service.artifacts.lock().unwrap();
        store.get_mut(id).unwrap().until = Instant::now() - Duration::from_secs(1);
    }

    #[test]
    fn expired_artifacts_are_gone_and_capacity_can_be_reused() {
        let service = ScreenshotService::default();
        let budget = MemoryBudget::default();
        insert(&service, &budget, "old", 3).unwrap();
        expire(&service, "old");
        assert!(service.read("old", 7).is_err());
        assert_eq!(budget.used_bytes(), 0);
        insert(&service, &budget, "new", 3).unwrap();
        assert!(service.read("new", 7).is_ok());
    }

    #[test]
    fn synchronous_host_setup_still_reaps_expired_images_without_api_reads() {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let service = ScreenshotService::with_reap_interval(Duration::from_millis(5));
        let budget = MemoryBudget::default();
        insert(&service, &budget, "idle", 3).unwrap();
        expire(&service, "idle");
        let until = Instant::now() + Duration::from_secs(10);
        while budget.used_bytes() != 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn cache_reports_measured_store_and_read_cost_without_changing_capture_timings() {
        let service = ScreenshotService::default();
        let inserted = insert(&service, &MemoryBudget::default(), "timed", 3).unwrap();
        let store = &inserted["timings"]["protectedMemoryStore"];
        assert_eq!(store["status"], "measured");
        assert!(store["elapsedNs"].as_u64() > Some(0));
        let (read, _) = service.read("timed", 7).unwrap();
        let (again, _) = service.read("timed", 7).unwrap();
        assert_eq!(read["capturedAt"], 1234);
        assert_eq!(&again["timings"]["protectedMemoryStore"], store);
        let cost = &read["timings"]["protectedMemoryRead"];
        assert_eq!(cost["status"], "measured");
        assert!(cost["elapsedNs"].as_u64() > Some(0));
    }

    /// A plugin state in a directory of its own.
    struct Home(PluginState, std::path::PathBuf);

    impl Home {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("connector-shot-{}", uuid::Uuid::new_v4()));
            Self(PluginState::new(dir.clone()).unwrap(), dir)
        }
    }

    impl std::ops::Deref for Home {
        type Target = PluginState;
        fn deref(&self) -> &PluginState {
            &self.0
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    #[tokio::test]
    async fn screen_locked_precedes_runtime_errors_for_every_capture_source() {
        let (bridge, mut requests) = crate::bridge::test_queued_bridge().await;
        let state = Home::new();
        for source in ["auto", "webview_native", "window_native", "dom_rendering"] {
            for bring in [false, true] {
                let args = json!({"source": source, "bringToFront": bring});
                connector_client::screen::force_screen_locked(Some(Some(true)));
                let result = tokio::time::timeout(
                    Duration::from_millis(500),
                    handle(&args, &bridge, None, &state),
                )
                .await;
                connector_client::screen::force_screen_locked(None);
                let error = result
                    .expect("locked screenshot must fail promptly")
                    .unwrap_err();
                assert_eq!(error["code"], "screen_locked", "{source}/{bring}: {error}");
                let message = error["message"].as_str().unwrap();
                assert!(!message.contains("--bring-to-front"));
            }
        }
        assert!(
            requests.try_recv().is_err(),
            "no runtime query or focus attempt"
        );
    }

    #[tokio::test]
    async fn wrong_arguments_are_refused_although_the_window_is_busy() {
        let (bridge, _requests) = crate::bridge::test_queued_bridge().await;
        let state = Home::new();
        let everything = vec!["backend".to_owned(), "ui".to_owned()];
        let _busy = state.workflow.resources.try_acquire(everything).unwrap();
        for (args, code) in [
            (json!([]), "invalid_arguments"),
            (json!({"bogus": 1}), "invalid_arguments"),
            (json!({"windowId": 7}), "invalid_arguments"),
            (json!({"source": "x11"}), "invalid_arguments"),
            (json!({"format": "gif"}), "invalid_arguments"),
            (json!({"quality": 0}), "invalid_arguments"),
            (json!({"quality": 101}), "invalid_arguments"),
            (json!({"maxWidth": 0}), "invalid_arguments"),
            (json!({"maxBytes": 0}), "invalid_arguments"),
            (json!({"timeoutMs": 30_001}), "invalid_arguments"),
            (json!({"selector": ""}), "invalid_arguments"),
            (json!({"selector": "#a", "target": {}}), "invalid_arguments"),
            (json!({"save": "yes"}), "invalid_arguments"),
            (json!({"overwrite": 1}), "invalid_arguments"),
            (json!({"redaction": "none"}), "redaction_policy_not_allowed"),
            (
                json!({"allowWindowPreparation": true}),
                "window_preparation_not_allowed",
            ),
        ] {
            let error = handle(&args, &bridge, None, &state).await.unwrap_err();
            assert_eq!(error["code"], code, "{args}: {error}");
        }
    }

    #[test]
    fn an_absent_argument_and_null_are_the_same() {
        let args = json!({
            "maxBytes": 3 * 1024 * 1024, "maxWidth": null, "target": null, "source": null,
            "quality": 70, "overwrite": true, "redaction": "required",
        });
        let options = Options::parse(&args).unwrap();
        assert_eq!(options.output.max_bytes, Some(3 * 1024 * 1024));
        assert_eq!(
            (options.output.max_width, options.output.quality),
            (None, Some(70))
        );
        assert_eq!(
            (options.source, options.window_id.as_str()),
            (CaptureSource::Auto, "main")
        );
        assert!(options.include_image && !options.save && options.output.format.is_none());
    }

    /// Runs a request against a page that is not a real one.
    async fn shoot(args: Value, host: &Fake, state: &PluginState) -> Result<Value, Value> {
        shoot_page(None, args, host, state).await
    }

    /// [`shoot`], where the page answers a snapshot with `snapshot`, or never.
    async fn shoot_page(
        snapshot: Option<Value>,
        args: Value,
        host: &Fake,
        state: &PluginState,
    ) -> Result<Value, Value> {
        let (bridge, mut requests) = crate::bridge::test_queued_bridge().await;
        let options = Options::parse(&args)?;
        let deadline = tokio::time::Instant::now() + options.timeout;
        let generation = state.workflow.inspection_authorize(&args)?;
        let shot = super::shoot(&options, host, None, deadline, generation, &bridge, state);
        let page = async {
            while let Some(request) = requests.recv().await {
                let request: Value = serde_json::from_str(&request).unwrap();
                if let Some(snapshot) = &snapshot {
                    let answer = json!({"id": request["id"], "result": snapshot});
                    crate::bridge::test_page_message(&bridge, answer).await;
                }
            }
        };
        tokio::select! {
            shot = shot => shot,
            () = page => panic!("the page is gone"),
        }
    }

    /// Caches `e1`, whose element the page knows, as a snapshot does.
    async fn cache_ref(state: &PluginState) {
        let refs = json!({"e1": {
            "tag": "button", "role": "button", "name": "Save", "selector": "#save",
            "identity": "id-1",
        }});
        let refs = serde_json::from_value(refs).unwrap();
        state.number_refs("main").await.merge(refs).await;
    }

    #[tokio::test]
    async fn a_ref_is_looked_up_by_the_identity_the_snapshot_gave_it() {
        let state = Home::new();
        let unasked = Fake::answering(|_, _| panic!("nothing to ask the page for"));
        let error = shoot(json!({"selector": "@e1"}), &unasked, &state).await;
        assert_eq!(error.unwrap_err()["code"], "ref_not_cached");

        cache_ref(&state).await;
        let host = Fake::answering(|question, _| {
            assert_eq!(question["ref"], json!({"id": "e1", "identity": "id-1"}));
            Ok(json!({"error": {"code": "stale_ref", "message": "ref=e1 is gone"}}))
        });
        let error = shoot(json!({"selector": "@e1"}), &host, &state).await;
        assert_eq!(error.unwrap_err()["code"], "stale_ref");
        assert_eq!(host.asked(), ["prepare"], "a missing element stays missing");
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn an_image_can_be_read_again_and_is_saved_as_a_real_file() {
        let state = Home::new();
        let host = Fake::default();
        let args = json!({"save": true, "nameHint": "My shot"});
        let shot = shoot(args, &host, &state).await.unwrap();
        let read = json!({"artifactId": shot["artifactId"]});
        let read = artifact_handle("artifact_read", &read, &state).unwrap();
        assert_eq!(read["base64"], shot["base64"]);
        assert_eq!(read["mimeType"], "image/png");

        let image = base64::engine::general_purpose::STANDARD;
        let image = image.decode(shot["base64"].as_str().unwrap()).unwrap();
        let path = shot["artifact"]["path"].as_str().unwrap();
        assert!(
            path.contains("My-shot") || path.contains("my-shot"),
            "{path}"
        );
        assert_eq!(std::fs::read(path).unwrap(), image);
        assert_eq!(shot["artifact"]["width"], 80);
        assert_eq!(shot["timings"]["diskSave"]["status"], "measured");
        assert!(shot.get("saveWarning").is_none());
        let manifest = state.artifacts_dir().join("manifest.jsonl");
        let entries = std::fs::read_to_string(&manifest).unwrap();
        // The manifest is JSON, so a Windows path is written with its backslashes escaped.
        let listed = serde_json::to_string(path).unwrap();
        assert!(entries.contains(&listed[1..listed.len() - 1]), "{entries}");

        let blocked = manifest.join("below");
        let args = json!({"save": true, "outputDir": blocked, "includeImage": false});
        let shot = shoot(args, &host, &state).await.unwrap();
        assert_eq!(shot["saveWarning"]["code"], "artifact_save_failed");
        assert!(shot.get("base64").is_none());
        assert!(shot["artifactId"].is_string(), "it can still be read");
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn labels_are_drawn_on_the_elements_of_the_refs_callers_hold() {
        let state = Home::new();
        cache_ref(&state).await;
        let host = Fake::answering(|question, _| {
            let command = question["cmd"].as_str().unwrap();
            let mut answer = super::super::fake::answer(command);
            if command == "prepare" {
                assert_eq!(question["labels"], json!([["e1", "id-1"]]));
                answer["notDrawn"]["stale"] = json!(["e7", "e8"]);
                answer["notDrawn"]["covered"] = json!(["e9"]);
            }
            answer["labels"] = json!([["e1", {"x": 2, "y": 3, "width": 9, "height": 9}]]);
            Ok(answer)
        });
        let shot = shoot(json!({"annotate": true}), &host, &state)
            .await
            .unwrap();
        assert_eq!(shot["annotated"], true);
        let label = &shot["annotations"][0];
        assert_eq!(
            (&label["ref"], &label["label"]),
            (&json!("e1"), &json!("1"))
        );
        assert_eq!(
            (&label["name"], &label["selector"]),
            (&json!("Save"), &json!("#save"))
        );
        assert_eq!(label["rectPx"], json!({"x": 4, "y": 6}));
        assert_eq!(
            shot["notAnnotated"],
            json!({"count": 3, "stale": ["e7-e8"], "covered": ["e9"]})
        );
        let refs = std::fs::read_to_string(shot["refsPath"].as_str().unwrap()).unwrap();
        assert!(refs.contains("id-1"), "{refs}");
    }

    /// Buttons with these numbers, as the page describes them.
    #[cfg(feature = "capture-codec")]
    fn buttons<const N: usize>(numbers: [usize; N]) -> Value {
        let button = |n| {
            let button = json!({
                "tag": "button", "role": "button", "name": "Save", "selector": "button",
                "identity": format!("id-{n}"),
            });
            (format!("e{n}"), button)
        };
        Value::Object(numbers.into_iter().map(button).collect())
    }

    /// A page with an element to capture, and the refs it was asked to label.
    #[cfg(feature = "capture-codec")]
    fn asked_labels() -> (Fake, Arc<Mutex<Value>>) {
        let asked = Arc::new(Mutex::new(Value::Null));
        let log = asked.clone();
        let host = Fake::answering(move |question, _| {
            if question["cmd"] == "prepare" {
                *log.lock().unwrap() = question["labels"].clone();
            }
            let mut answer = super::super::fake::answer(question["cmd"].as_str().unwrap());
            answer["target"] = json!({"x": 2, "y": 3, "width": 9, "height": 9});
            Ok(answer)
        });
        (host, asked)
    }

    // A label on every ref that still works makes the picture unreadable.
    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn refs_from_before_the_last_snapshot_get_no_label() {
        let state = Home::new();
        let refs = |numbers| serde_json::from_value(numbers).unwrap();
        for shown in [buttons([1, 2]), buttons([2, 3])] {
            let snapshot = crate::state::DomEntry {
                refs: refs(shown),
                snapshot_at: Some(Instant::now()),
                ..Default::default()
            };
            state.number_refs("main").await.store(snapshot).await;
        }
        let found = state.number_refs("main").await;
        found.merge(refs(buttons([10]))).await;

        let (host, asked) = asked_labels();
        let shot = shoot(json!({"annotate": true}), &host, &state).await;
        let labels = json!([["e2", "id-2"], ["e3", "id-3"], ["e10", "id-10"]]);
        assert_eq!(*asked.lock().unwrap(), labels);
        let shot = shot.unwrap();
        assert_eq!(shot["notAnnotated"]["count"], 0);
        let file = std::fs::read(shot["refsPath"].as_str().unwrap()).unwrap();
        let file: serde_json::Map<_, _> = serde_json::from_slice(&file).unwrap();
        assert_eq!(file.keys().collect::<Vec<_>>(), ["e10", "e2", "e3"]);
        let earlier = shoot(json!({"selector": "@e1"}), &host, &state).await;
        assert!(earlier.is_ok(), "it still works: {earlier:?}");
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn without_any_refs_the_elements_are_numbered_first() {
        let warned = |shot: &Value| {
            let warnings = shot["warnings"].as_array().unwrap();
            warnings.iter().any(|w| w["code"] == "labels_incomplete")
        };
        for truncated in [false, true] {
            let state = Home::new();
            let (host, asked) = asked_labels();
            let snapshot = json!({
                "snapshot": "- button", "refs": buttons([4, 5]), "meta": {"truncated": truncated},
            });
            let args = json!({"annotate": true});
            let shot = shoot_page(Some(snapshot), args, &host, &state).await;
            let labels = json!([["e4", "id-4"], ["e5", "id-5"]]);
            assert_eq!(*asked.lock().unwrap(), labels);
            assert_eq!(warned(&shot.unwrap()), truncated);
        }

        let state = Home::new();
        let args = json!({"annotate": true, "timeoutMs": 100});
        let (host, _) = asked_labels();
        let shot = shoot_page(None, args, &host, &state);
        let shot = tokio::time::timeout(Duration::from_secs(5), shot).await;
        let error = shot.expect("the snapshot has no more time than the capture");
        assert_eq!(error.unwrap_err()["code"], "capture_timeout");
        assert!(host.asked().is_empty());
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn the_refs_of_a_labelled_image_outlive_the_instance_that_took_it() {
        let first = Home::new();
        let second = PluginState::new(first.1.clone()).unwrap();
        assert_ne!(second.log_dir, first.log_dir);
        cache_ref(&second).await;
        let shot = shoot(json!({"annotate": true}), &Fake::default(), &second).await;
        let shot = shot.unwrap();
        let refs = std::path::Path::new(shot["refsPath"].as_str().unwrap());
        assert!(refs.starts_with(first.artifacts_dir()), "{refs:?}");
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn a_revoked_caller_gets_no_image_and_none_is_kept() {
        let (bridge, _requests) = crate::bridge::test_queued_bridge().await;
        let state = Home::new();
        let options = Options::parse(&json!({})).unwrap();
        let deadline = tokio::time::Instant::now() + options.timeout;
        let revoked = state.workflow.inspection_authorize(&json!({})).unwrap() + 1;
        let host = Fake::default();
        let error = super::shoot(&options, &host, None, deadline, revoked, &bridge, &state).await;
        assert_eq!(error.unwrap_err()["code"], "unauthorized");
        assert!(state.screenshot.lock().is_empty());
    }
}
