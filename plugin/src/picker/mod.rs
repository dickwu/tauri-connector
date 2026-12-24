//! Application-owned active selection. Transport requests are bounded waiters,
//! never owners of the page interaction, deadline, result or resource lease.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use connector_client::inspection::PickerRequest;
use serde_json::{Value, json};
use tauri::Manager;
use tokio::sync::Notify;

use crate::{
    bridge::Bridge,
    handlers::now_ms,
    state::PluginState,
    workflow::resources::{LateOutcome, Lease, LeaseRequest, ResourceArbiter},
};

mod session;

use session::{Answer, Authorized, LivePage, Unfinished};

pub(crate) const MAX_ACTIVE: usize = 4;
const MAX_RETAINED: usize = 128;
const RETENTION: Duration = Duration::from_secs(300);
const MAX_METADATA: usize = 16 * 1024;
const MAX_IMAGE_TOTAL: usize = 32 * 1024 * 1024;
/// How long the page gets to hear that its picker is over. A busy or covered
/// page can take seconds to run the command.
const ACKNOWLEDGE: Duration = Duration::from_millis(5000);
/// From then on: how long it gets to swallow the rest of the user's gesture and
/// confirm. The page itself gives up after two seconds.
const CLEANUP: Duration = Duration::from_millis(3000);
/// How often a waiting task looks at what no page reports: the deadline, the
/// connection and the authorization.
const HOST_CHECK: Duration = Duration::from_millis(250);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}
fn error(code: &str) -> Value {
    error_with(code, explain(code))
}
fn error_with(code: &str, message: &str) -> Value {
    json!({"code":code,"message":message,"stage":"inspection","businessActionDispatched":false})
}
/// A refusal that another moment may lift.
fn full(code: &str) -> Value {
    let mut refusal = error(code);
    refusal["retryableBeforeDispatch"] = json!(true);
    refusal
}

/// `cleanup_unconfirmed` once the window is no longer reserved.
const CLEANUP_NEVER_CONFIRMED: &str = "The page never confirmed that the picker is gone. Its window is free again; if the picker still shows there, cancel again or reload the page";

/// What a code means and what helps, if anything does.
fn explain(code: &str) -> &'static str {
    match code {
        "unauthorized" => "The authorization is missing, belongs to another caller or was revoked",
        "picker_not_found" => "This app instance knows no picker with that pickerId",
        "picker_gone" => "The app no longer keeps the result of that picker; start a new one",
        "request_key_conflict" => {
            "That requestKey belongs to a picker with other options; use a new key"
        }
        "picker_limit_reached" => {
            "The app already has as many open pickers as it allows; finish or cancel one first"
        }
        "picker_registry_full" => {
            "The app keeps as many picker results as it can and none is old enough to drop; try again in a few minutes"
        }
        "expired" => "The picker's timeoutMs passed first",
        "cancelled" => "The picker was cancelled",
        "target_changed" => {
            "The page was reloaded or replaced, or its window closed, and the picker with it; start a new one"
        }
        "input_isolation_unavailable" => {
            "The page cannot keep the user's click from the app: the connector was not there when the page began to load, or the page has no top layer. Reload the page and try again"
        }
        "picker_gesture_in_progress" => {
            "A key or mouse button is still held down in the window. Release it and try again; cancelling again ends a picker without waiting for it"
        }
        "picker_install_failed" => "The picker could not be set up in the page",
        "picker_failed" => "The picker's script failed in the page",
        "cleanup_unconfirmed" => {
            "The page did not confirm that the picker is gone, so its window stays reserved for up to a minute. To free it now, cancel again, reload the page or run `tauri-connector resources release <pickerId>` (MCP: resources with action=release and requestId=<pickerId>)"
        }
        "selection_metadata_rejected" => {
            "The page's description of the selected element is incomplete or too large"
        }
        "artifact_not_found" => "The app keeps no picker image with that artifactId",
        "capture_context_changed" => {
            "The page or the selected element changed before the screenshot was taken"
        }
        "geometry_timeout" => {
            "The page did not say in time where the selected element is, so there is no screenshot"
        }
        "geometry_unknown" => {
            "The place of the selected element in the captured image could not be determined"
        }
        "capture_timeout" => "The screenshot was not ready before the picker's timeoutMs passed",
        "capture_budget_exceeded" => "The screenshot is larger than the app may keep",
        "capture_not_ready" => "The page was still loading or its window was minimized",
        "capture_backend_unavailable" => "This app has no such screenshot source",
        "capture_target_ambiguous" => {
            "Windows of the app with the same title are at the same place, so the picture could show another one; use the source webview_native"
        }
        "redaction_unavailable" => {
            "Sensitive parts of the page could not be masked, so the screenshot was dropped"
        }
        "window_not_visible" => {
            "The page does not answer while its window is minimized, hidden or covered; bring it to the front"
        }
        "screen_locked" => "The page does not answer while the screen is locked",
        "window_not_ready" | "bridge_not_connected" | "page_not_ready" | "page_navigating" => {
            "The page is still loading; try again when it is ready"
        }
        "origin_not_injected" => {
            "The window shows a page outside the plugin's injection scope (the app's own pages, its devUrl and the window URLs in its Tauri config), so waiting will not help"
        }
        "capture_failed" => "The screenshot could not be taken",
        _ => "The picker could not go on",
    }
}

pub struct PickerService {
    registry: Arc<Mutex<Registry>>,
}
#[derive(Default)]
struct Registry {
    records: HashMap<String, Arc<Record>>,
    keys: HashMap<(u64, String), String>,
    gone: VecDeque<String>,
}
impl Registry {
    /// Nothing outlives its retention, whatever became of its cleanup.
    fn reap(&mut self) {
        let expired: Vec<_> = self
            .records
            .iter()
            .filter_map(|(id, record)| {
                let mut e = lock(&record.inner);
                (Instant::now() >= e.retained_until).then(|| {
                    e.lease.take();
                    id.clone()
                })
            })
            .collect();
        for id in expired {
            self.records.remove(&id);
            self.keys.retain(|_, v| v != &id);
            self.gone.push_back(id);
        }
        while self.gone.len() > 256 {
            self.gone.pop_front();
        }
    }
}
impl Default for PickerService {
    fn default() -> Self {
        let registry = Arc::new(Mutex::new(Registry::default()));
        let weak = Arc::downgrade(&registry);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                lock(&registry).reap();
            }
        });
        Self { registry }
    }
}
struct Record {
    inner: Mutex<Entry>,
    notify: Notify,
}
impl Record {
    /// Changes the entry and wakes everybody who waits for news.
    fn update<T>(&self, change: impl FnOnce(&mut Entry) -> T) -> T {
        let result = change(&mut lock(&self.inner));
        self.notify.notify_waiters();
        result
    }

    /// Returns once `done` holds. Applies the host's own decisions meanwhile,
    /// so none of them has to wait for the page.
    async fn until(&self, authorized: Authorized<'_>, done: impl Fn(&Entry) -> bool) {
        loop {
            let changed = self.notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let permitted = authorized();
            let (finished, news) = {
                let mut e = lock(&self.inner);
                let revision = e.revision;
                e.enforce(permitted);
                (done(&e), e.revision != revision)
            };
            if news {
                self.notify.notify_waiters();
            }
            if finished {
                return;
            }
            let _ = tokio::time::timeout(HOST_CHECK, changed).await;
        }
    }
}
struct Entry {
    id: String,
    nonce: String,
    generation: u64,
    request: PickerRequest,
    deadline: Instant,
    deadline_ms: u64,
    retained_until: Instant,
    retained_ms: u64,
    context: Value,
    status: String,
    revision: u64,
    sequence: u64,
    selection: Option<Value>,
    screenshot: Value,
    image: Option<Vec<u8>>,
    /// `pending` while the lease is held, `unconfirmed` once it has become an
    /// expiring hold in the arbiter.
    cleanup: String,
    cleanup_deadline: Option<Instant>,
    /// The page has said itself that the picker is over.
    acknowledged: bool,
    /// The page gave up on input that was still held down.
    gesture: bool,
    complete: bool,
    lease: Option<Lease>,
    arbiter: ResourceArbiter,
    warnings: Vec<String>,
    error: Option<Value>,
    cancel_capture: bool,
    metadata_reservation: Option<crate::workflow::budget::Reservation>,
    image_reservation: Option<crate::workflow::budget::Reservation>,
    connection_pin: Option<crate::bridge::BridgeConnectionPin>,
}
impl Entry {
    fn active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "created" | "installing" | "awaiting_selection"
        )
    }
    /// Until the deadline.
    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
    fn open(&self) -> bool {
        self.active() && !self.left().is_zero()
    }
    /// How long the page still has to confirm; `None` once that is settled.
    fn cleanup_left(&self) -> Option<Duration> {
        let deadline = self
            .cleanup_deadline
            .filter(|_| self.cleanup == "pending")?;
        Some(deadline.saturating_duration_since(Instant::now()))
    }
    fn terminal(&mut self, status: &str) -> bool {
        if !self.active() {
            return false;
        }
        self.status = status.into();
        self.cleanup_deadline = Some(Instant::now() + ACKNOWLEDGE);
        self.revision += 1;
        self.retained_until = Instant::now() + RETENTION;
        self.retained_ms = now_ms() + RETENTION.as_millis() as u64;
        if status != "selected" && self.screenshot["status"] == "pending" {
            self.screenshot = json!({"status":"cancelled"});
        }
        true
    }
    fn fail(&mut self, why: Value) {
        if self.terminal("failed") {
            self.warnings.push(match why["code"].as_str() {
                Some(code @ ("picker_failed" | "selection_metadata_rejected")) => code.into(),
                _ => "picker_install_failed".into(),
            });
            self.error = Some(why);
        }
    }
    fn target_changed(&mut self) {
        self.terminal("target_changed");
        self.cancel_capture = true;
        self.lose_image("capture_context_changed");
    }
    /// False if nobody waits for the image any more.
    fn lose_image(&mut self, code: &str) -> bool {
        if self.screenshot["status"] != "pending" {
            return false;
        }
        self.screenshot = json!({"status":"failed","error":{"code":code,"message":explain(code)}});
        self.revision += 1;
        true
    }
    fn revoke(&mut self) {
        self.terminal("cancelled");
        self.cancel_capture = true;
        self.selection = None;
        self.image = None;
        self.image_reservation.take();
        if self.screenshot["status"] == "pending" {
            self.screenshot = json!({"status":"cancelled"});
            self.revision += 1;
        }
    }
    /// What the host decides without the page.
    fn enforce(&mut self, authorized: bool) {
        if !authorized {
            self.revoke();
        }
        if self
            .connection_pin
            .as_ref()
            .is_some_and(|pin| !pin.is_current())
        {
            self.target_changed();
        }
        if self.left().is_zero() {
            self.terminal("expired");
            if self.lose_image("expired") {
                self.cancel_capture = true;
            }
        }
    }

    /// The page has nothing of this picker any more, so its window is free.
    fn cleaned(&mut self, status: &str) {
        if self.cleanup == "context_destroyed" || self.cleanup == status {
            return;
        }
        if self.cleanup == "unconfirmed" {
            self.arbiter.settle_late(&self.id, LateOutcome::Succeeded);
            self.warnings
                .retain(|warning| warning != "cleanup_unconfirmed");
        }
        self.cleanup = status.into();
        self.lease.take();
        self.revision += 1;
    }
    /// The page may still have the picker, so its window stays reserved. A lease
    /// would do so for ever; a hold is listed, can be released and expires.
    fn give_up(&mut self) {
        if self.cleanup != "pending" {
            return;
        }
        if let Some(lease) = self.lease.take() {
            lease.quarantine_request("picker_cleanup_unconfirmed", Some(&self.id));
        }
        self.cleanup = "unconfirmed".into();
        self.warnings.push("cleanup_unconfirmed".into());
        self.revision += 1;
    }
    /// For how many milliseconds the hold of [`Self::give_up`] still lasts.
    fn hold(&self) -> Option<u64> {
        if self.cleanup != "unconfirmed" {
            return None;
        }
        self.arbiter.list()["quarantined"]
            .as_array()?
            .iter()
            .find(|hold| hold["requestId"] == self.id)?["expiresInMs"]
            .as_u64()
    }

    /// Takes in what came of a question. False if it brought no news.
    fn hear(&mut self, answer: Answer, authorized: bool) -> bool {
        self.enforce(authorized);
        let revision = self.revision;
        match answer {
            Answer::Report(report) => return self.accept(&report),
            Answer::Absent(_) => {
                self.target_changed();
                self.cleaned("confirmed");
            }
            Answer::Replaced => {
                self.target_changed();
                self.cleaned("context_destroyed");
            }
            Answer::Failed(why) => self.fail(why),
            Answer::Silent => {}
        }
        self.revision != revision
    }

    fn accept(&mut self, report: &Value) -> bool {
        if self.cleanup == "context_destroyed"
            || report["pickerId"] != self.id
            || report["nonce"] != self.nonce
            || report["context"] != self.context
        {
            return false;
        }
        let Some(sequence) = report["sequence"].as_u64().filter(|n| *n > self.sequence) else {
            return false;
        };
        self.sequence = sequence;
        let status = report["status"].as_str().unwrap_or_default();
        if status == "selected" && self.open() {
            let selection = &report["selection"];
            if selection.is_object()
                && selection.to_string().len() <= MAX_METADATA
                && let Ok(selection) = sanitize_selection(selection)
            {
                self.selection = Some(selection);
                self.terminal("selected");
            } else {
                self.fail(error("selection_metadata_rejected"));
            }
        } else if matches!(
            status,
            "cancelled" | "expired" | "target_changed" | "failed"
        ) {
            self.terminal(status);
        } else if status == "awaiting_selection"
            && self.active()
            && self.status != "awaiting_selection"
        {
            self.status = status.into();
            self.revision += 1;
        }
        if status != "awaiting_selection" && !self.acknowledged {
            self.acknowledged = true;
            self.cleanup_deadline = Some(Instant::now() + CLEANUP);
        }
        match report["cleanup"]["status"].as_str() {
            Some(done @ ("confirmed" | "context_destroyed")) => self.cleaned(done),
            Some("unconfirmed") => {
                self.gesture = report["cleanup"]["heldInputs"]
                    .as_u64()
                    .is_some_and(|held| held > 0);
                self.give_up();
            }
            _ => {}
        }
        true
    }
    fn report(&self, include_image: bool) -> Value {
        let mut screenshot = self.screenshot.clone();
        if include_image && let Some(bytes) = &self.image {
            use base64::Engine;
            screenshot["image"]["base64"] =
                json!(base64::engine::general_purpose::STANDARD.encode(bytes));
            screenshot["image"]["mimeType"] = json!("image/png");
        }
        let hold = self.hold();
        let mut cleanup =
            json!({"status":self.cleanup,"leaseReleased":self.lease.is_none() && hold.is_none()});
        if self.cleanup == "unconfirmed" {
            let code = if self.gesture {
                "picker_gesture_in_progress"
            } else {
                "cleanup_unconfirmed"
            };
            let message = if self.gesture || hold.is_some() {
                explain(code)
            } else {
                CLEANUP_NEVER_CONFIRMED
            };
            cleanup["error"] = json!({"code":code,"message":message});
        }
        if let Some(ms) = hold {
            cleanup["holdExpiresInMs"] = json!(ms);
        }
        let error = self.error.clone().or_else(|| {
            matches!(self.status.as_str(), "target_changed" | "expired")
                .then(|| error(&self.status))
        });
        json!({"pickerId":self.id,"requestKey":self.request.request_key,"status":self.status,"revision":self.revision,
            "resultComplete":self.complete,"context":self.context,"selection":self.selection,"screenshot":screenshot,
            "cleanup":cleanup,"deadlineAtMs":self.deadline_ms,
            "retainedUntil":self.retained_ms,"businessActionDispatched":false,"sideEffects":[],"error":error,"warnings":self.warnings,
            "limitations":["No isolation guarantee against earlier page-global listeners","Light DOM element boundaries only","Selection does not authorize workflow spec mutation","Screenshot and selection are separate observations"]})
    }
}

// Defense in depth: only known bounded metadata is accepted from a page result.
fn sanitize_selection(value: &Value) -> Result<Value, Value> {
    let mut out = serde_json::Map::new();
    for key in [
        "selectionId",
        "capturedAtMs",
        "context",
        "semanticVersion",
        "tag",
        "role",
        "name",
        "description",
        "states",
        "rect",
        "coordinateSpace",
        "visible",
        "actionable",
        "locatorCandidates",
        "redaction",
        "warnings",
    ] {
        if let Some(value) = value.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    for field in ["name", "description", "tag", "role"] {
        if out
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|text| text.len() > 256)
        {
            return Err(error("selection_metadata_rejected"));
        }
    }
    if out
        .get("locatorCandidates")
        .and_then(Value::as_array)
        .is_none_or(|c| c.len() > 5)
    {
        return Err(error("selection_metadata_rejected"));
    }
    if out
        .get("redaction")
        .is_none_or(|r| r["status"] != "applied")
    {
        return Err(error("selection_metadata_rejected"));
    }
    Ok(Value::Object(out))
}
impl PickerService {
    pub fn window_closed(&self, window: &str) {
        let registry = lock(&self.registry);
        for record in registry.records.values() {
            let mut e = lock(&record.inner);
            if e.request.window_id == window && (!e.complete || e.cleanup == "unconfirmed") {
                e.target_changed();
                e.cleaned("context_destroyed");
                record.notify.notify_waiters();
            }
        }
    }

    pub fn page_changed(&self, window: &str) {
        self.window_closed(window);
    }

    fn reserve(
        &self,
        request: PickerRequest,
        generation: u64,
        arbiter: &ResourceArbiter,
    ) -> Result<(Arc<Record>, bool), Value> {
        let mut registry = lock(&self.registry);
        registry.reap();
        if let Some(key) = &request.request_key
            && let Some(id) = registry.keys.get(&(generation, key.clone()))
        {
            let record = registry.records[id].clone();
            if lock(&record.inner).request.fingerprint() != request.fingerprint() {
                return Err(error("request_key_conflict"));
            }
            return Ok((record, false));
        }
        let active = registry
            .records
            .values()
            .filter(|r| {
                let e = lock(&r.inner);
                e.active() || e.cleanup == "pending"
            })
            .count();
        if active >= MAX_ACTIVE {
            return Err(full("picker_limit_reached"));
        }
        if registry.records.len() >= MAX_RETAINED {
            return Err(full("picker_registry_full"));
        }
        let id = format!(
            "{}:picker:{}",
            crate::identity::app_instance_id(),
            uuid::Uuid::new_v4()
        );
        // One UI-window lease permits independent windows but intersects the
        // existing workflow and legacy parent/UI-window leases and quarantine.
        let lease = arbiter.try_acquire(
            LeaseRequest::exclusive([format!("ui/window/{}", request.window_id)])
                .held_by(format!("webview_select_element {id}")),
        )?;
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
        let deadline_ms = now_ms() + request.timeout_ms;
        let entry = Entry {
            id: id.clone(),
            nonce: uuid::Uuid::new_v4().to_string(),
            generation,
            deadline,
            deadline_ms,
            retained_until: deadline + RETENTION,
            retained_ms: deadline_ms + RETENTION.as_millis() as u64,
            context: Value::Null,
            status: "created".into(),
            revision: 1,
            sequence: 0,
            selection: None,
            screenshot: json!({"status":if request.capture_screenshot {"pending"} else {"not_requested"}}),
            image: None,
            cleanup: "pending".into(),
            cleanup_deadline: None,
            acknowledged: false,
            gesture: false,
            complete: false,
            lease: Some(lease),
            arbiter: arbiter.clone(),
            warnings: vec![],
            error: None,
            cancel_capture: false,
            metadata_reservation: None,
            image_reservation: None,
            connection_pin: None,
            request,
        };
        if let Some(key) = &entry.request.request_key {
            registry.keys.insert((generation, key.clone()), id.clone());
        }
        let record = Arc::new(Record {
            inner: Mutex::new(entry),
            notify: Notify::new(),
        });
        registry.records.insert(id, record.clone());
        Ok((record, true))
    }
    fn get(&self, id: &str, generation: u64) -> Result<Arc<Record>, Value> {
        let registry = lock(&self.registry);
        let record = registry.records.get(id).ok_or_else(|| {
            error(if registry.gone.iter().any(|gone| gone == id) {
                "picker_gone"
            } else {
                "picker_not_found"
            })
        })?;
        let e = lock(&record.inner);
        if e.generation != generation {
            return Err(error("unauthorized"));
        }
        if Instant::now() >= e.retained_until {
            return Err(error("picker_gone"));
        }
        Ok(record.clone())
    }
    fn save_image(&self, record: &Record, image: Vec<u8>, metadata: Value) -> bool {
        let store_started = Instant::now();
        let registry = lock(&self.registry);
        let used: usize = registry
            .records
            .values()
            .map(|r| lock(&r.inner).image.as_ref().map_or(0, Vec::len))
            .sum();
        let mut e = lock(&record.inner);
        if e.connection_pin
            .as_ref()
            .is_some_and(|pin| !pin.is_current())
        {
            e.target_changed();
            return false;
        }
        if Instant::now() >= e.deadline
            || e.cancel_capture
            || e.screenshot["status"] != "pending"
            || used.saturating_add(image.len()) > MAX_IMAGE_TOTAL
        {
            return false;
        }
        e.image = Some(image);
        e.screenshot = metadata;
        e.screenshot["status"] = json!("captured");
        e.screenshot["widthPx"] = e.screenshot["image"]["widthPx"].clone();
        e.screenshot["heightPx"] = e.screenshot["image"]["heightPx"].clone();
        e.screenshot["mimeType"] = json!("image/png");
        e.screenshot["artifactId"] = json!(format!("{}:image", e.id));
        e.screenshot["retainedUntil"] = json!(e.retained_ms);
        if !e.screenshot["timings"].is_object() {
            e.screenshot["timings"] = json!({"clock":"monotonic"});
        }
        e.screenshot["timings"]["protectedMemoryStore"] =
            crate::screenshot::elapsed_stage(store_started);
        e.revision += 1;
        true
    }
}

/// Read already masked bytes through the same authority as picker get.
/// The opaque artifact handle is not a filesystem path or a bearer credential.
pub fn artifact_read(id: &str, args: &Value, state: &PluginState) -> Result<Value, Value> {
    let generation = state.workflow.inspection_authorize(args)?;
    let picker_id = id
        .strip_suffix(":image")
        .ok_or_else(|| error("artifact_not_found"))?;
    let record = state.picker.get(picker_id, generation)?;
    let e = lock(&record.inner);
    let bytes = e
        .image
        .as_ref()
        .ok_or_else(|| error("artifact_not_found"))?;
    let mut report = json!({"artifact":e.screenshot,"context":e.context});
    if args
        .get("includeImage")
        .or_else(|| args.get("includeBase64"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        use base64::Engine;
        report["base64"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
        report["mimeType"] = json!("image/png");
    }
    if !state.workflow.inspection_authorized(generation) {
        return Err(error("unauthorized"));
    }
    Ok(report)
}

pub async fn handle(
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Result<Value, Value> {
    let generation = state.workflow.inspection_authorize(args)?;
    let authorized = || state.workflow.inspection_authorized(generation);
    let request = PickerRequest::parse(args)?;
    let cancel_request = request.action == "cancel";
    let convenience = request.convenience;
    let wait = Duration::from_millis(request.wait_ms);
    let include_image = request.include_image;
    let record = if request.action == "start" {
        let app = app.ok_or_else(|| error("window_not_ready"))?;
        validate_window(app, &request.window_id).await?;
        let (record, new) = state
            .picker
            .reserve(request, generation, &state.workflow.resources)?;
        if new {
            match state.workflow.reserve_inspection_memory(64 * 1024) {
                Ok(reservation) => lock(&record.inner).metadata_reservation = Some(reservation),
                Err(failure) => {
                    record.update(|e| {
                        e.fail(failure.clone());
                        e.cleaned("confirmed");
                        e.complete = true;
                    });
                    return Err(failure);
                }
            }
            tauri::async_runtime::spawn(session::run(
                Unfinished(record.clone()),
                bridge.clone(),
                app.clone(),
                state.clone(),
            ));
        }
        record
    } else {
        let record = state
            .picker
            .get(request.picker_id.as_deref().unwrap_or_default(), generation)?;
        if cancel_request {
            let unconfirmed = record.update(|e| {
                e.terminal("cancelled");
                if e.screenshot["status"] == "pending" {
                    e.cancel_capture = true;
                    e.screenshot = json!({"status":"cancelled"});
                    e.revision += 1;
                }
                e.cleanup == "unconfirmed"
            });
            if unconfirmed {
                let page = LivePage {
                    bridge,
                    app,
                    record: &record,
                    authorized: &authorized,
                };
                session::cancel_again(&record, &page, &authorized).await;
            }
        }
        record
    };
    let revision = lock(&record.inner).revision;
    let news = record.until(&authorized, |e| {
        e.complete
            || if convenience {
                !e.active()
            } else {
                e.revision != revision
            }
    });
    let _ = tokio::time::timeout(wait, news).await;
    if !authorized() {
        return Err(error("unauthorized"));
    }
    let mut report = lock(&record.inner).report(include_image);
    if cancel_request {
        report["cancellationAccepted"] = json!(true);
    }
    if !authorized() {
        return Err(error("unauthorized"));
    }
    Ok(report)
}
async fn validate_window(app: &tauri::AppHandle, label: &str) -> Result<(), Value> {
    let window = app.get_webview_window(label).ok_or_else(|| {
        error_with(
            "window_not_ready",
            &format!(
                "The app has no webview window labelled '{label}' (it may still be starting, or the label is wrong); `tauri-connector windows` lists them"
            ),
        )
    })?;
    let url = crate::webview_url::current_async(&window, Duration::from_secs(2))
        .await
        .map_err(|reason| session::refusal(&reason))?;
    if !crate::identity::origin_allowed(app, &url) {
        return Err(error("origin_not_injected"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
