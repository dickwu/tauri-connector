//! Authorized, process-local IPC observation. Capture never mutates workflow history.
mod events;
mod log_queue;
mod monitor;
mod redact;
mod store;
use crate::workflow::resources::{LEASE_QUEUE_WAIT, LeaseRequest};
use crate::{
    bridge::{Bridge, BridgeError},
    identity,
    state::PluginState,
};
use connector_client::outcome::WorkflowError;
pub(crate) use events::is_event_name;
use log_queue::LogQueue;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use store::Store;

/// How long a new page has to come up. After that its window's log and
/// sessions wait for the next page.
const REAPPLY_WITHIN: Duration = Duration::from_secs(30);
const REAPPLY_EVERY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CaptureOptions {
    #[serde(default = "metadata")]
    pub result_policy: String,
    #[serde(default = "metadata")]
    pub argument_policy: String,
    #[serde(default)]
    pub follow_pages: bool,
    #[serde(default)]
    pub commands: Vec<String>,
}
fn metadata() -> String {
    "metadata".into()
}
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            result_policy: metadata(),
            argument_policy: metadata(),
            follow_pages: false,
            commands: Vec::new(),
        }
    }
}
impl CaptureOptions {
    fn validate(&self) -> Result<(), Value> {
        if !matches!(self.result_policy.as_str(), "metadata" | "preview")
            || !matches!(self.argument_policy.as_str(), "metadata" | "preview")
            || self.commands.len() > 50
            || self.commands.iter().any(|c| c.is_empty() || c.len() > 256)
        {
            return Err(error(
                "invalid_arguments",
                "Invalid capture policy or command filter",
            ));
        }
        Ok(())
    }
    fn matches(&self, command: &Value) -> bool {
        self.commands.is_empty()
            || command
                .as_str()
                .is_some_and(|c| self.commands.iter().any(|filter| filter == c))
    }
}
#[derive(Default)]
pub struct CaptureService {
    store: Mutex<Store>,
    operations: tokio::sync::Mutex<()>,
    maintenance_started: AtomicBool,
    wake: Arc<tokio::sync::Notify>,
    listeners: Mutex<events::Listeners>,
    event_log: OnceLock<Arc<LogQueue<events::ReceivedEvent>>>,
    monitors: Mutex<HashMap<String, monitor::Monitor>>,
    ipc_log: OnceLock<Arc<LogQueue<Value>>>,
}
impl Drop for CaptureService {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}
impl CaptureService {
    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Write out what is on its way to the event and IPC logs, so that a read
    /// or a clear of them covers everything recorded before it.
    pub(crate) async fn flush_logs(&self) {
        if let Some(log) = self.event_log.get() {
            log.flush().await;
        }
        if let Some(log) = self.ipc_log.get() {
            log.flush().await;
        }
    }
    fn start_maintenance(
        self: &Arc<Self>,
        workflow: &Arc<crate::workflow::WorkflowService>,
        bridge: &Bridge,
    ) {
        self.wake.notify_one();
        if self.maintenance_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let wake = self.wake.clone();
        let workflow = workflow.clone();
        let bridge = bridge.clone();
        tokio::spawn(async move {
            loop {
                let Some(service) = weak.upgrade() else {
                    return;
                };
                let serial = service.operations.lock().await;
                let jobs = {
                    let mut store = service.store();
                    store.authorize_domains(|g| workflow.inspection_authorized(g));
                    store.expire();
                    store.take_cleanup()
                };
                for job in jobs {
                    expire_page_leases(&bridge, job).await;
                }
                let next = {
                    let mut store = service.store();
                    store.expire();
                    store.next_deadline()
                };
                if next.is_none() {
                    service.maintenance_started.store(false, Ordering::Release);
                    return;
                }
                let deadline = next.unwrap().min(Instant::now() + Duration::from_secs(1));
                drop(serial);
                drop(service);
                tokio::select! {_=tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))=>{},_=wake.notified()=>{}}
            }
        });
    }
    pub fn set_preview_commands(&self, commands: Vec<String>) {
        self.store().preview_commands = commands
            .into_iter()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .take(50)
            .collect();
    }
    pub fn set_preview_paths(&self, paths: Vec<String>) {
        self.store().preview_paths = paths
            .into_iter()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .take(50)
            .collect();
    }
    /// What a page observed: events for its sessions, calls for its log, or
    /// both. The answer tells it which of the two to go on with.
    pub fn ingest(
        &self,
        window: &str,
        payload: Value,
        workflow: &crate::workflow::WorkflowService,
    ) -> Value {
        let logged = payload
            .get("monitor")
            .is_some_and(|batch| self.record_calls(window, batch));
        let source = payload["sourceId"].as_str().map(str::to_owned);
        let captured = source.is_some_and(|source| {
            let mut store = self.store();
            store.expire();
            store.authorize_domains(|generation| workflow.inspection_authorized(generation));
            let accepted = store.accepts_source(window, &source);
            if accepted {
                store.ingest(window, payload);
            }
            accepted
        });
        self.wake.notify_one();
        json!({
            "accepted": captured || logged,
            "continueCapture": captured,
            "continueMonitor": logged,
        })
    }
    pub fn window_closed(&self, window: &str) {
        self.detach_monitor(window);
        self.store().interrupt_window(window);
        self.wake.notify_one();
    }
    pub fn revoke_all(&self) {
        self.store().authorize_domains(|_| false);
        self.wake.notify_one();
    }
    /// The page of `window` is ready. Gives it the log and the sessions that
    /// outlived the last page. Never replays business IPC, and sends nothing
    /// when there is nothing to put back.
    pub async fn page_changed(&self, window: &str, state: &PluginState, bridge: &Bridge) {
        let wanted = || self.monitor_wanted(window) || self.store().follow_wanted(window);
        if !wanted() {
            return;
        }
        let document = identity::bridge_key(window);
        let deadline = tokio::time::Instant::now() + REAPPLY_WITHIN;
        loop {
            // Shared: it waits for a command that is using the window. A
            // quarantine is about the app's data, so it does not matter here.
            let request = LeaseRequest::shared([format!("ui/window/{window}")])
                .held_by("ipc capture after a page load");
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let arbiter = &state.workflow.resources;
            match arbiter.acquire_within(request, remaining).await {
                Ok(_lease) => {
                    if self.monitor_wanted(window) {
                        let _ = self.start_log(window, state, bridge).await;
                    }
                    if self.store().follow_wanted(window) {
                        self.follow(window, state, bridge).await;
                    }
                }
                Err(busy) => {
                    let message = busy["message"].as_str().unwrap_or("The window is in use");
                    let busy = WorkflowError::new("resource_busy", "acquiring", message);
                    self.monitor_problem(window, &busy);
                    self.store().follow_problem(window, &busy);
                }
            }
            if !wanted()
                || tokio::time::Instant::now() >= deadline
                || !identity::verify_bridge_key(window, &document)
            {
                return;
            }
            tokio::time::sleep(REAPPLY_EVERY).await;
        }
    }

    /// Have the new page observe for the sessions that follow their window.
    async fn follow(&self, window: &str, state: &PluginState, bridge: &Bridge) {
        let _serial = self.operations.lock().await;
        let context = match bridge.runtime_context(window, 2000).await {
            Ok(context) => context,
            Err(cause) => {
                self.store().follow_problem(window, &bridge_error(cause));
                return;
            }
        };
        let authorized = |domain| state.workflow.inspection_authorized(domain);
        let (source, mut config, domain) = {
            let mut store = self.store();
            store.authorize_domains(authorized);
            store.expire();
            let source = store.source(window, json!(context));
            store.follow_source(window, &source);
            let (config, domain) = (store.config(&source), store.active_domain(&source));
            (source, config, domain)
        };
        if config["enabled"] != true {
            return;
        }
        // These sessions were running when the page began to load.
        config["startup"] = json!(true);
        let reply = apply(bridge, window, config, &|| domain.is_some_and(authorized)).await;
        let mut store = self.store();
        if let Ok(acknowledgement) = &reply {
            store.note_source_hook(&source, acknowledgement);
        }
        store.acknowledge_source(&source, reply.err());
    }
}
async fn expire_page_leases(bridge: &Bridge, job: Value) {
    let Some(window) = job["windowId"].as_str() else {
        return;
    };
    let script = format!(
        "((job)=>{{const c=window.__CONNECTOR_CAPTURE__;if(!c)return {{cleaned:true}};const s=c.status();if(s.sourceId!==job.sourceId||Object.keys(job.context).some(key=>s.context?.[key]!==job.context[key]))return {{cleaned:true,sourceChanged:true}};return c.expireLeases(job.sessionIds);}})({})",
        crate::runtime::json(&job)
    );
    // Only remove already-installed leases. Never install runtime, reacquire wrappers,
    // await an application invocation, or replay an operation during cleanup.
    let _ = bridge
        .execute_js_for_window_with_request_id(
            &script,
            500,
            window,
            &uuid::Uuid::new_v4().to_string(),
        )
        .await;
}
pub(crate) fn error(code: &str, message: &str) -> Value {
    json!({"code":code,"message":message,"stage":"inspection","retryableBeforeDispatch":false})
}
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn bridge_error(cause: BridgeError) -> WorkflowError {
    crate::handlers::bridge_error_outcome(cause)
        .error
        .unwrap_or_else(|| WorkflowError::new("execution_failed", "inspection", "No reason given"))
}
/// Whether asking the page again can help. Installing the connector's hook
/// twice is harmless, so a missing answer is no obstacle.
fn transient(error: &WorkflowError) -> bool {
    error.retryable_before_dispatch
        || matches!(error.code.as_str(), "outcome_unknown" | "resource_busy")
        || error.reason.as_deref() == Some("self_test_timeout")
}
/// Why a page does not observe its IPC calls, from what its script answered.
fn unobserved(reply: &Value) -> WorkflowError {
    let reason = reply["reason"].as_str();
    let message = match reason {
        Some("post_message") => "This page sends its IPC calls with postMessage, through an object that wry freezes, so they cannot be observed. Tauri does that for the rest of a page's life once its IPC protocol has failed: usually because connect-src in the app's Content Security Policy lacks `ipc: http://ipc.localhost`, or because a command returned text that is not JSON with `tauri::ipc::Response`. Correct that and reload the page".into(),
        Some("hook_bypassed") => "Another script replaced the function that sends this page's IPC calls (window.fetch) with one that does not call the function it replaced, so the calls cannot be observed".into(),
        Some("self_test_refused") => format!(
            "Tauri refused the connector's own command, so this page could not report its IPC calls. Grant `connector:default` to the window in the app's capabilities. Tauri said: {}",
            reply["detail"].as_str().unwrap_or_default()
        ),
        Some("self_test_timeout") => "The page did not finish a test IPC call, or hand over what it has recorded, in time. It may still be loading, or its main thread is busy".into(),
        Some("page_changed") => "The window shows a new page, which is told to observe its IPC calls when it is ready. Ask again in a moment".into(),
        _ => match (reply["error"].as_str(), reply["code"].as_str()) {
            (Some(error), _) => error.into(),
            (None, Some(code)) => format!("The page refused to observe its IPC calls: {code}"),
            (None, None) => "The page did not confirm that it observes its IPC calls".into(),
        },
    };
    let mut error = WorkflowError::new("observation_failed", "inspection", message);
    error.reason = reason.map(str::to_owned);
    error
}
/// Say in a report why a page does not observe.
fn explain(report: &mut Value, problem: &WorkflowError) {
    report["reason"] = reason_of(problem).into();
    report["message"] = problem.message.as_str().into();
}
fn reason_of(problem: &WorkflowError) -> &str {
    problem.reason.as_ref().unwrap_or(&problem.code)
}
/// Asks the capture script of the window's page.
async fn ask_capture(
    bridge: &Bridge,
    window: &str,
    args: Value,
    authorize: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Value, WorkflowError> {
    #[cfg(test)]
    if let Some(reply) = service_tests::page_reply(&args) {
        return Ok(reply);
    }
    let request_id = uuid::Uuid::new_v4().to_string();
    bridge
        .execute_runtime_authorized(window, "ipcCapture", args, 2000, &request_id, authorize)
        .await
        .map_err(bridge_error)
}
async fn apply(
    bridge: &Bridge,
    window: &str,
    mut config: Value,
    authorize: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Value, WorkflowError> {
    let expected = config["context"].clone();
    let desired = config["enabled"] == true;
    config["action"] = json!("configure");
    config["selfTest"] = json!(desired);
    let reply = ask_capture(bridge, window, config, authorize).await?;
    if reply["applied"] != json!(desired) || reply["context"] != expected {
        return Err(unobserved(&reply));
    }
    Ok(reply)
}
fn revoked() -> Value {
    error("unauthorized", "Capture authorization was revoked")
}
pub async fn handle(
    tool: &str,
    args: &Value,
    state: &PluginState,
    bridge: &Bridge,
) -> Result<Value, Value> {
    let requested_at = Instant::now();
    let domain = state.workflow.inspection_authorize(args)?;
    let allowed = if tool == "ipc_query" {
        &[
            "captureSessionId",
            "cursor",
            "invocationId",
            "phase",
            "limit",
            "maxBytes",
            "authToken",
        ][..]
    } else {
        &[
            "action",
            "windowId",
            "options",
            "captureSessionId",
            "authToken",
        ][..]
    };
    if !args.is_object()
        || args
            .as_object()
            .unwrap()
            .keys()
            .any(|key| !allowed.contains(&key.as_str()))
    {
        return Err(error("invalid_arguments", "Unknown IPC capture argument"));
    }
    if tool == "ipc_query" {
        return query(args, domain, state, bridge).await;
    }
    if tool != "ipc_capture" {
        return Err(error("unsupported_feature", "Unknown capture operation"));
    }
    let result = match required(args, "action")? {
        "start" => start(args, domain, requested_at, state, bridge).await,
        action @ ("status" | "stop") => {
            if args.get("windowId").is_some() || args.get("options").is_some() {
                return Err(error(
                    "invalid_arguments",
                    "Status and stop only accept captureSessionId",
                ));
            }
            let id = required(args, "captureSessionId")?;
            if action == "stop" {
                stop(id, domain, state, bridge).await
            } else {
                status(id, domain, state, bridge).await
            }
        }
        _ => Err(error(
            "invalid_arguments",
            "Capture action must be start, status, or stop",
        )),
    };
    state.capture.wake.notify_one();
    if !state.workflow.inspection_authorized(domain) {
        state.capture.revoke_all();
        return Err(revoked());
    }
    result
}
async fn query(
    args: &Value,
    domain: u64,
    state: &PluginState,
    bridge: &Bridge,
) -> Result<Value, Value> {
    for field in ["limit", "maxBytes"] {
        if args.get(field).is_some_and(|v| v.as_u64().is_none()) {
            return Err(error(
                "invalid_arguments",
                "Query bounds must be positive integers",
            ));
        }
    }
    for field in ["cursor", "invocationId"] {
        if args
            .get(field)
            .is_some_and(|v| v.as_str().is_none_or(|s| s.is_empty() || s.len() > 256))
        {
            return Err(error("invalid_arguments", "Invalid capture query filter"));
        }
    }
    if args
        .get("phase")
        .is_some_and(|v| !matches!(v.as_str(), Some("started" | "succeeded" | "failed")))
    {
        return Err(error("invalid_arguments", "Invalid capture phase"));
    }
    let id = required(args, "captureSessionId")?;
    // Without the page's word, no events could also mean that it misses them.
    let observing = check(id, domain, state, bridge).await?;
    let mut store = state.capture.store();
    store.expire();
    store.authorize_domains(|g| state.workflow.inspection_authorized(g));
    let mut result = store.query(id, domain, args)?;
    if !state.workflow.inspection_authorized(domain) {
        return Err(revoked());
    }
    if result["desired"] == true
        && let Some((observing, _)) = observing
    {
        result["applied"] = json!(observing.as_ref().ok());
        if let Err(problem) = observing {
            result["reason"] = reason_of(&problem).into();
        }
    }
    Ok(result)
}
async fn start(
    args: &Value,
    domain: u64,
    requested_at: Instant,
    state: &PluginState,
    bridge: &Bridge,
) -> Result<Value, Value> {
    if args.get("captureSessionId").is_some() {
        return Err(error(
            "invalid_arguments",
            "Start does not accept captureSessionId",
        ));
    }
    let window = args
        .get("windowId")
        .map(|_| required(args, "windowId"))
        .transpose()?
        .unwrap_or("main");
    let options: CaptureOptions =
        serde_json::from_value(args.get("options").cloned().unwrap_or(json!({})))
            .map_err(|_| error("invalid_arguments", "Invalid capture options"))?;
    options.validate()?;
    let capture = &state.capture;
    // Hook installation is a UI mutation and cannot cross unknown-write
    // quarantine. The lease comes before `operations` here and after a page load.
    let request = LeaseRequest::exclusive(["backend".into(), format!("ui/window/{window}")])
        .held_by("ipc_capture start");
    let _lease = state
        .workflow
        .resources
        .acquire_within(request, LEASE_QUEUE_WAIT)
        .await?;
    let _serial = capture.operations.lock().await;
    let provisional = {
        let mut store = capture.store();
        store.expire();
        if store.reservation.is_none() {
            Some(state.workflow.reserve_inspection_memory(16 * 1024 * 1024)?)
        } else {
            None
        }
    };
    let context = bridge
        .runtime_context(window, 2000)
        .await
        .map_err(|cause| json!(bridge_error(cause)))?;
    if !state.workflow.inspection_authorized(domain) {
        return Err(revoked());
    }
    let (id, source, config) = {
        let mut store = capture.store();
        store.expire();
        store.authorize_domains(|g| state.workflow.inspection_authorized(g));
        let source = store.source(window, json!(context));
        let charge = if store.reservation.is_none() {
            Some(match provisional {
                Some(charge) => charge,
                None => state.workflow.reserve_inspection_memory(16 * 1024 * 1024)?,
            })
        } else {
            None
        };
        let id = store.start_at(domain, window, options, &source, requested_at)?;
        if store.reservation.is_none() {
            store.reservation = charge;
        }
        let config = store.config(&source);
        (id, source, config)
    };
    capture.start_maintenance(&state.workflow, bridge);
    let applied = apply(bridge, window, config, &|| {
        state.workflow.inspection_authorized(domain)
    })
    .await;
    if !state.workflow.inspection_authorized(domain) {
        capture.revoke_all();
        return Err(revoked());
    }
    match applied {
        Ok(acknowledgement) => {
            let mut store = capture.store();
            store.expire();
            store.note_source_hook(&source, &acknowledgement);
            store.acknowledge_source(&source, None);
            store.status(&id, domain)
        }
        Err(cause) => {
            let rollback = {
                let mut store = capture.store();
                let config = store.stop_config(&id, domain).ok().flatten();
                store.remove(&id);
                config
            };
            if let Some(mut config) = rollback {
                config["drain"] = json!(true);
                let enabled = config["enabled"] == true;
                let _ = apply(bridge, window, config, &|| {
                    !enabled || state.workflow.inspection_authorized(domain)
                })
                .await;
            }
            Err(json!(cause))
        }
    }
}
async fn stop(id: &str, domain: u64, state: &PluginState, bridge: &Bridge) -> Result<Value, Value> {
    let capture = &state.capture;
    // Later nothing would show that calls were missed.
    check(id, domain, state, bridge).await?;
    let _serial = capture.operations.lock().await;
    if !state.workflow.inspection_authorized(domain) {
        return Err(revoked());
    }
    let (window, config) = {
        let store = capture.store();
        (store.target(id, domain)?.0, store.stop_config(id, domain)?)
    };
    let acknowledgement = match config {
        Some(config) => {
            let enabled = config["enabled"] == true;
            let authorize = || !enabled || state.workflow.inspection_authorized(domain);
            Some(apply(bridge, &window, config, &authorize).await)
        }
        None => None,
    };
    let mut store = capture.store();
    let cleaned = acknowledgement
        .as_ref()
        .is_none_or(|r| r.as_ref().is_ok_and(|v| v["drainConfirmed"] == true));
    if !cleaned {
        let missing = acknowledgement
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|v| v["queuedEvents"].as_u64())
            .unwrap_or(0)
            .saturating_add(1);
        store.note_gap(id, missing);
    }
    if let Some(Ok(reply)) = &acknowledgement {
        store.count_dropped(reply);
    }
    let mut result = store.stop(id, domain)?;
    result["hookCleanupAcknowledged"] = json!(cleaned);
    if let Some(Err(cause)) = acknowledgement {
        result["hookCleanupError"] = json!(cause);
    }
    Ok(result)
}
/// Reads only. A page that does not answer leaves the session as it is.
async fn status(
    id: &str,
    domain: u64,
    state: &PluginState,
    bridge: &Bridge,
) -> Result<Value, Value> {
    let observing = check(id, domain, state, bridge).await?;
    let mut store = state.capture.store();
    store.expire();
    let mut result = store.status(id, domain)?;
    let Some((observing, hook)) = observing else {
        return Ok(result);
    };
    if result["desired"] == true {
        result["applied"] = json!(observing.as_ref().ok());
        if let Err(problem) = &observing {
            explain(&mut result, problem);
        }
    }
    result["hookStatus"] = hook;
    Ok(result)
}
/// Whether the page of a running session observes now, or why nobody knows,
/// and what it reports about its hook. An app can replace the function that the
/// hook wraps, and Tauri can change to a transport that hides its calls: nobody
/// tells the host.
async fn check(
    id: &str,
    domain: u64,
    state: &PluginState,
    bridge: &Bridge,
) -> Result<Option<(Result<bool, WorkflowError>, Value)>, Value> {
    let (window, source) = {
        let mut store = state.capture.store();
        store.expire();
        if store.status(id, domain)?["desired"] != true {
            return Ok(None);
        }
        store.target(id, domain)?
    };
    let authorize = || state.workflow.inspection_authorized(domain);
    let hook = ask_capture(bridge, &window, json!({"action":"status"}), &authorize).await;
    Ok(Some(match hook {
        Ok(hook) => (state.capture.store().note_check(&source, &hook), hook),
        Err(problem) => {
            let hook =
                json!({"status":"unknown","applied":null,"coverage":"unavailable","error":problem});
            (Err(problem), hook)
        }
    }))
}
fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| {
            error(
                "invalid_arguments",
                "Required capture identifier is missing or invalid",
            )
        })
}

#[cfg(test)]
mod service_tests;
