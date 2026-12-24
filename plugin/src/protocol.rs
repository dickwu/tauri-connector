use connector_client::outcome::{EffectStatus, ExecutionOutcome, ExecutionStatus, WorkflowError};
use serde::{Deserialize, Serialize};

/// Incoming request from MCP server via external WebSocket.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub id: String,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    // --- Session ---
    Ping,

    /// Workflow lifecycle operations execute only in the application service.
    Workflow {
        operation: String,
        #[serde(default)]
        args: serde_json::Value,
    },

    /// Authenticated inspection lifecycle, handled by application services.
    Inspection {
        operation: String,
        #[serde(default)]
        args: serde_json::Value,
    },

    // --- JavaScript Execution ---
    ExecuteJs {
        script: String,
        #[serde(default = "default_window")]
        window_id: String,
        /// Page-side deadline; defaults to 30 s.
        #[serde(default, alias = "timeoutMs", skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// The caller asserts the script only reads (CLI `get title/url/...`):
        /// an unknown outcome then has no effect and quarantines nothing.
        #[serde(
            default,
            alias = "readOnly",
            skip_serializing_if = "std::ops::Not::not"
        )]
        read_only: bool,
    },
    BridgeStatus,

    /// List or release resource quarantines left by unknown outcomes.
    Resources {
        #[serde(default)]
        action: Option<String>,
        #[serde(default, alias = "requestId")]
        request_id: Option<String>,
        #[serde(default)]
        all: Option<bool>,
    },

    // --- Screenshot ---
    Screenshot {
        #[serde(default = "default_format")]
        format: String,
        #[serde(default = "default_quality")]
        quality: u8,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default = "default_window")]
        window_id: String,
        #[serde(default)]
        save: Option<bool>,
        #[serde(default)]
        output_dir: Option<String>,
        #[serde(default)]
        name_hint: Option<String>,
        #[serde(default)]
        overwrite: Option<bool>,
        #[serde(default)]
        selector: Option<String>,
        /// Largest encoded image to return; the image is scaled down to fit.
        #[serde(default, alias = "maxBytes", skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
        #[serde(default)]
        annotate: Option<bool>,
    },

    // --- DOM ---
    DomSnapshot {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        snapshot_type: Option<String>,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        max_depth: Option<u64>,
        #[serde(default)]
        max_elements: Option<u64>,
        #[serde(default)]
        max_tokens: Option<u64>,
        #[serde(default)]
        no_split: Option<bool>,
        #[serde(default)]
        react_enrich: Option<bool>,
        #[serde(default)]
        follow_portals: Option<bool>,
        #[serde(default)]
        shadow_dom: Option<bool>,
        /// Return the ref table too. Absent means yes: older CLIs cache it.
        #[serde(
            default,
            alias = "includeRefs",
            skip_serializing_if = "Option::is_none"
        )]
        include_refs: Option<bool>,
        /// How long the page may spend walking the DOM.
        #[serde(
            default,
            alias = "timeBudgetMs",
            skip_serializing_if = "Option::is_none"
        )]
        time_budget_ms: Option<u64>,
        #[serde(default = "default_window")]
        window_id: String,
    },
    GetCachedDom {
        /// Longest text or HTML field to return.
        #[serde(default, alias = "maxChars", skip_serializing_if = "Option::is_none")]
        max_chars: Option<usize>,
        /// Return the raw page HTML as well.
        #[serde(
            default,
            alias = "includeHtml",
            skip_serializing_if = "Option::is_none"
        )]
        include_html: Option<bool>,
        #[serde(default = "default_window")]
        window_id: String,
    },

    // --- Element Operations ---
    FindElement {
        selector: String,
        #[serde(default = "default_strategy")]
        strategy: String,
        #[serde(default)]
        target: Option<String>,
        /// Most matches to return.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default = "default_window")]
        window_id: String,
    },
    GetStyles {
        selector: String,
        #[serde(default)]
        properties: Option<Vec<String>>,
        #[serde(default = "default_window")]
        window_id: String,
    },
    /// Compatibility alias for the app-owned active picker inspection operation.
    SelectElement {
        #[serde(flatten)]
        args: serde_json::Value,
    },
    GetPointedElement {
        #[serde(default = "default_window")]
        #[allow(dead_code)]
        window_id: String,
    },

    // --- Interaction ---
    Interact {
        action: String,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default = "default_strategy")]
        strategy: String,
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
        #[serde(default)]
        direction: Option<String>,
        #[serde(default)]
        distance: Option<f64>,
        /// Option value or label for `select`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, alias = "targetSelector")]
        target_selector: Option<String>,
        #[serde(default, alias = "targetX")]
        target_x: Option<f64>,
        #[serde(default, alias = "targetY")]
        target_y: Option<f64>,
        #[serde(default)]
        steps: Option<u32>,
        #[serde(default, alias = "durationMs")]
        duration_ms: Option<u32>,
        #[serde(default, alias = "dragStrategy")]
        drag_strategy: Option<String>,
        #[serde(default = "default_window")]
        window_id: String,
    },
    Keyboard {
        #[serde(default = "default_keyboard_action")]
        action: String,
        /// CSS selector or snapshot ref to focus first; without it keys go to
        /// the focused element.
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        modifiers: Option<Vec<String>>,
        #[serde(default = "default_window")]
        window_id: String,
    },
    WaitFor {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default = "default_strategy")]
        strategy: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default, alias = "loadState")]
        load_state: Option<String>,
        #[serde(default, alias = "fn", alias = "condition")]
        function: Option<String>,
        #[serde(default)]
        state: Option<String>,
        #[serde(default = "default_timeout")]
        timeout: u64,
        #[serde(default = "default_window")]
        window_id: String,
    },
    Locator {
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        placeholder: Option<String>,
        #[serde(default)]
        alt: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default, alias = "testId", alias = "testid")]
        test_id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        exact: Option<bool>,
        #[serde(default)]
        first: Option<bool>,
        #[serde(default)]
        last: Option<bool>,
        #[serde(default)]
        nth: Option<usize>,
        #[serde(default)]
        action: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default = "default_window")]
        window_id: String,
    },

    // --- Window Management ---
    WindowList,
    WindowInfo {
        #[serde(default = "default_window")]
        window_id: String,
    },
    WindowResize {
        #[serde(default = "default_window")]
        window_id: String,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
    },
    /// Natively unminimize, show and focus a window (no webview round trip),
    /// so a hidden page starts rendering frames again.
    WindowFocus {
        #[serde(default = "default_window")]
        window_id: String,
    },

    // --- IPC ---
    BackendState,
    #[allow(clippy::enum_variant_names)]
    IpcExecuteCommand {
        command: String,
        #[serde(default)]
        args: Option<serde_json::Value>,
        #[serde(default = "default_window", alias = "windowId")]
        window_id: String,
        /// How long to wait for the command; defaults to 15 s.
        #[serde(default, alias = "timeoutMs", skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    IpcMonitor {
        action: String,
        #[serde(default = "default_window", alias = "windowId")]
        window_id: String,
    },
    IpcGetCaptured {
        #[serde(default)]
        filter: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default = "default_ipc_limit")]
        limit: usize,
        #[serde(default)]
        since: Option<u64>,
        /// Only entries after this `debug_mark`.
        #[serde(default, alias = "sinceMark", skip_serializing_if = "Option::is_none")]
        since_mark: Option<String>,
    },
    IpcEmitEvent {
        event_name: String,
        #[serde(default)]
        payload: Option<serde_json::Value>,
    },

    // --- Logs ---
    ConsoleLogs {
        #[serde(default = "default_lines")]
        lines: usize,
        #[serde(default)]
        filter: Option<String>,
        #[serde(default)]
        level: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        /// Only entries after this `debug_mark`.
        #[serde(default, alias = "sinceMark", skip_serializing_if = "Option::is_none")]
        since_mark: Option<String>,
        #[serde(default = "default_window")]
        window_id: String,
    },
    ClearLogs {
        #[serde(default = "default_all")]
        source: String,
    },
    ReadLogFile {
        source: String,
        #[serde(default = "default_read_lines")]
        lines: usize,
        #[serde(default)]
        level: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default)]
        since: Option<u64>,
        #[serde(default)]
        window_id: Option<String>,
        /// Only entries after this `debug_mark`.
        #[serde(default, alias = "sinceMark", skip_serializing_if = "Option::is_none")]
        since_mark: Option<String>,
        /// Read the previous run's log.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<bool>,
    },

    // --- Event Capture ---
    IpcListen {
        action: String,
        #[serde(default)]
        events: Option<Vec<String>>,
        /// Only events for this window; absent means the whole app.
        #[serde(default, alias = "windowId", skip_serializing_if = "Option::is_none")]
        window_id: Option<String>,
    },
    EventGetCaptured {
        #[serde(default)]
        event: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default = "default_ipc_limit")]
        limit: usize,
        #[serde(default)]
        since: Option<u64>,
        /// Only entries after this `debug_mark`.
        #[serde(default, alias = "sinceMark", skip_serializing_if = "Option::is_none")]
        since_mark: Option<String>,
    },

    // --- Runtime Capture ---
    RuntimeGetCaptured {
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        level: Option<String>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default)]
        since: Option<u64>,
        #[serde(default)]
        since_mark: Option<String>,
        #[serde(default = "default_ipc_limit")]
        limit: usize,
        #[serde(default)]
        window_id: Option<String>,
    },

    // --- Artifacts ---
    ArtifactList {
        #[serde(default)]
        kind: Option<String>,
        #[serde(default = "default_ipc_limit")]
        limit: usize,
    },
    ArtifactRead {
        artifact: String,
    },
    ArtifactCompare {
        #[serde(alias = "baselineId")]
        before: String,
        #[serde(alias = "currentId")]
        after: String,
        #[serde(default = "default_threshold")]
        threshold: f64,
    },
    ArtifactPrune {
        #[serde(default = "default_artifact_keep")]
        keep: usize,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default = "default_true")]
        delete_files: bool,
    },

    // --- Debug ---
    DebugMark {
        #[serde(default)]
        label: Option<String>,
    },
    DebugSnapshot {
        #[serde(default = "default_window")]
        window_id: String,
        #[serde(default)]
        include_dom: bool,
        #[serde(default)]
        include_screenshot: bool,
        #[serde(default)]
        include_logs: bool,
        #[serde(default)]
        include_ipc: bool,
        #[serde(default)]
        include_events: bool,
        #[serde(default)]
        include_runtime: bool,
        #[serde(default)]
        since: Option<u64>,
        #[serde(default)]
        since_mark: Option<String>,
        #[serde(default)]
        max_tokens: Option<u64>,
        #[serde(default)]
        screenshot_name_hint: Option<String>,
    },
    WebviewActAndVerify {
        action: String,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        target_selector: Option<String>,
        #[serde(default)]
        wait_for_selector: Option<String>,
        #[serde(default)]
        wait_for_text: Option<String>,
        #[serde(default = "default_timeout")]
        timeout: u64,
        #[serde(default)]
        verify_dom: bool,
        #[serde(default)]
        verify_screenshot: bool,
        #[serde(default)]
        include_logs: bool,
        #[serde(default)]
        include_ipc: bool,
        #[serde(default)]
        include_runtime: bool,
        #[serde(default = "default_window")]
        window_id: String,
    },

    // --- Search ---
    SearchSnapshot {
        pattern: String,
        #[serde(default = "default_context")]
        context: usize,
        #[serde(default = "default_snapshot_mode")]
        mode: String,
        /// Take a new snapshot instead of searching the cached one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fresh: Option<bool>,
        #[serde(default = "default_window")]
        window_id: String,
    },
}

fn default_window() -> String {
    "main".to_string()
}
fn default_format() -> String {
    "jpeg".to_string()
}
fn default_quality() -> u8 {
    80
}
fn default_strategy() -> String {
    "css".to_string()
}
fn default_keyboard_action() -> String {
    "type".to_string()
}
fn default_timeout() -> u64 {
    5000
}
fn default_lines() -> usize {
    50
}
fn default_ipc_limit() -> usize {
    100
}
fn default_all() -> String {
    "all".to_string()
}
fn default_read_lines() -> usize {
    100
}
fn default_context() -> usize {
    2
}
fn default_snapshot_mode() -> String {
    "ai".to_string()
}
fn default_threshold() -> f64 {
    0.0
}
fn default_artifact_keep() -> usize {
    50
}
fn default_true() -> bool {
    true
}

/// Response sent back to MCP server.
#[derive(Debug, Serialize)]
pub struct Response {
    pub id: String,
    #[serde(flatten)]
    pub payload: ResponsePayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ExecutionOutcome>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ResponsePayload {
    Success { result: serde_json::Value },
    Error { error: String },
}

impl Response {
    /// A request refused before dispatch, from a JSON error report. Details the
    /// report adds (`holders`, `quarantines`, `waitedMs`) go to `outcome.data`.
    pub fn rejected(id: String, error: &serde_json::Value) -> Self {
        let mut outcome = ExecutionOutcome::not_dispatched(
            reported_error(error, "preparing").unwrap_or_else(|| {
                WorkflowError::new(
                    "execution_failed",
                    "preparing",
                    "Operation was rejected before dispatch",
                )
            }),
        );
        outcome.data = error.clone();
        if let Some(details) = outcome.data.as_object_mut() {
            for field in ["code", "stage", "message", "retryableBeforeDispatch"] {
                details.remove(field);
            }
            if details.is_empty() {
                outcome.data = serde_json::Value::Null;
            }
        }
        Self::outcome_error(id, outcome)
    }

    /// Only an outcome that is still unknown isolates its resources. A definite
    /// failure releases them, even one that may have written something.
    pub fn requires_quarantine(&self) -> bool {
        self.outcome.as_ref().is_some_and(|outcome| {
            outcome.execution == ExecutionStatus::OutcomeUnknown
                && outcome.effect != EffectStatus::None
        })
    }

    pub fn not_dispatched(id: String, code: &str, message: impl Into<String>) -> Self {
        let outcome =
            ExecutionOutcome::not_dispatched(WorkflowError::new(code, "preparing", message));
        Self::outcome_error(id, outcome)
    }

    /// Keep typed execution facts intact; classify only registered legacy tool contracts.
    pub fn into_outcome(self, tool: &str) -> ExecutionOutcome {
        use connector_client::outcome::{legacy_error_outcome, legacy_outcome};
        match (self.outcome, self.payload) {
            (Some(mut outcome), ResponsePayload::Success { result }) => {
                outcome.data = result;
                outcome
            }
            (Some(outcome), ResponsePayload::Error { .. }) => outcome,
            (None, ResponsePayload::Success { result }) => legacy_outcome(tool, result),
            (None, ResponsePayload::Error { error }) => {
                let reported = serde_json::from_str(&error)
                    .ok()
                    .and_then(|report| reported_error(&report, "executing"));
                legacy_error_outcome(
                    tool,
                    reported.unwrap_or_else(|| {
                        WorkflowError::new("execution_failed", "executing", error)
                    }),
                )
            }
        }
    }

    pub fn success(id: String, result: serde_json::Value) -> Self {
        Self {
            id,
            payload: ResponsePayload::Success { result },
            outcome: None,
        }
    }

    /// A definite failure without effect. `error` may be a JSON report with
    /// its own `code`, `stage` and `message`.
    pub fn error(id: String, error: impl Into<String>) -> Self {
        Self {
            id,
            payload: ResponsePayload::Error {
                error: error.into(),
            },
            outcome: None,
        }
    }

    pub fn outcome_error(id: String, outcome: ExecutionOutcome) -> Self {
        let error = outcome
            .error
            .as_ref()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| "Tool execution or verification failed".into());
        Self {
            id,
            payload: ResponsePayload::Error { error },
            outcome: Some(outcome),
        }
    }

    /// On success the data moves into `result`: sending it in `outcome` too
    /// doubled every reply.
    pub fn with_outcome(id: String, mut outcome: ExecutionOutcome) -> Self {
        if !outcome.is_success(false) {
            return Self::outcome_error(id, outcome);
        }
        Self {
            id,
            payload: ResponsePayload::Success {
                result: outcome.data.take(),
            },
            outcome: Some(outcome),
        }
    }
}

/// The error in a JSON report such as `{"code", "stage", "message"}`.
fn reported_error(report: &serde_json::Value, stage: &str) -> Option<WorkflowError> {
    let text = |field: &str| report.get(field).and_then(serde_json::Value::as_str);
    let code = text("code")?;
    let mut error = WorkflowError::new(
        code,
        text("stage").unwrap_or(stage),
        text("message").unwrap_or(code),
    );
    error.retryable_before_dispatch = report
        .get("retryableBeforeDispatch")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Some(error)
}

/// Internal bridge message: plugin → webview JS.
#[derive(Debug, Serialize)]
pub struct BridgeCommand {
    pub id: String,
    pub script: String,
}

/// Internal bridge message: webview JS → plugin.
#[derive(Debug, Deserialize)]
pub struct BridgeResult {
    pub id: String,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<String>,
    /// Page-side effect observation for a rejected script. Only `"none"` is
    /// trusted; anything else keeps the effect possible.
    #[serde(default)]
    pub effect: Option<String>,
}

impl BridgeResult {
    pub fn reported_effect(&self) -> EffectStatus {
        if self.effect.as_deref() == Some("none") {
            EffectStatus::None
        } else {
            EffectStatus::Possible
        }
    }
}

/// App metadata for backend_state.
#[derive(Debug, Serialize)]
pub struct BackendState {
    pub app: AppInfo,
    pub tauri: TauriInfo,
    pub environment: EnvInfo,
    pub windows: Vec<WindowEntry>,
    pub timestamp: u128,
}

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub name: String,
    pub identifier: String,
    pub version: String,
}

#[derive(Debug, Serialize)]
pub struct TauriInfo {
    pub version: String,
}

#[derive(Debug, Serialize)]
pub struct EnvInfo {
    pub debug: bool,
    pub os: String,
    pub arch: String,
}

#[derive(Debug, Serialize)]
pub struct WindowEntry {
    pub label: String,
    pub title: String,
    pub visible: bool,
    pub focused: bool,
}

#[cfg(test)]
mod workflow_protocol_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn window_focus_defaults_to_the_main_window() {
        let request: Request =
            serde_json::from_value(json!({"id":"f1","type":"window_focus"})).unwrap();
        let Command::WindowFocus { window_id } = request.command else {
            panic!("wrong command");
        };
        assert_eq!(window_id, "main");
        let request: Request = serde_json::from_value(
            json!({"id":"f2","type":"window_focus","window_id":"secondary"}),
        )
        .unwrap();
        assert!(
            matches!(request.command, Command::WindowFocus { window_id } if window_id == "secondary")
        );
    }

    #[test]
    fn workflow_preserves_camel_case_service_arguments() {
        let request: Request = serde_json::from_value(json!({
            "id":"request-1", "type":"workflow", "operation":"workflow_resume",
            "args":{"runId":"run-1","expectedRevision":7,"checkpointId":"checkpoint-1","intent":"reconcile"}
        })).unwrap();
        let Command::Workflow { operation, args } = request.command else {
            panic!("wrong command");
        };
        assert_eq!(operation, "workflow_resume");
        assert_eq!(args["expectedRevision"], 7);
        assert_eq!(args["checkpointId"], "checkpoint-1");
    }

    #[test]
    fn response_failure_preserves_typed_outcome_and_legacy_error() {
        let mut outcome = ExecutionOutcome::failed(
            WorkflowError::new("condition_timeout", "verifying", "condition did not match"),
            EffectStatus::None,
        );
        outcome.data = json!({"found":false,"timeout":true});
        let wire =
            serde_json::to_value(Response::outcome_error("request-1".into(), outcome)).unwrap();
        assert_eq!(wire["error"], "condition did not match");
        assert_eq!(wire["outcome"]["error"]["code"], "condition_timeout");
        assert_eq!(wire["outcome"]["data"]["timeout"], true);
        assert!(wire.get("result").is_none());
    }

    #[test]
    fn success_carries_its_data_once() {
        let data = json!({"tag":"button","rows":[1, 2]});
        let mut outcome = ExecutionOutcome::completed(data.clone(), EffectStatus::Possible);
        outcome.dispatch = json!({"requestId":"r1"});
        let response = Response::with_outcome("request-1".into(), outcome);
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(wire["result"], data);
        assert!(wire["outcome"].get("data").is_none(), "{wire}");
        assert_eq!(wire["outcome"]["dispatch"]["requestId"], "r1");
        let outcome = response.into_outcome("webview_interact");
        assert_eq!(outcome.data, data, "a batch or verify step still reads it");
        assert_eq!(outcome.dispatch["requestId"], "r1");
    }

    #[test]
    fn untyped_errors_are_definite_and_json_reports_keep_their_code() {
        let outcome = Response::error("e".into(), "Invalid regex").into_outcome("webview_interact");
        assert_eq!(outcome.execution, ExecutionStatus::Failed);
        assert_eq!(outcome.effect, EffectStatus::None);
        let error = outcome.error.unwrap();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            ("execution_failed", "Invalid regex")
        );

        let report = json!({"code":"capture_failed","stage":"screenshot","message":"no frame"});
        let outcome = Response::error("e".into(), report.to_string()).into_outcome("ipc_capture");
        assert_eq!(outcome.execution, ExecutionStatus::Failed);
        let error = outcome.error.unwrap();
        assert_eq!(
            (
                error.code.as_str(),
                error.stage.as_str(),
                error.message.as_str()
            ),
            ("capture_failed", "screenshot", "no frame")
        );

        let bare = json!({"code":"picker_not_found"});
        let outcome = Response::error("e".into(), bare.to_string()).into_outcome("ipc_capture");
        assert_eq!(outcome.error.unwrap().message, "picker_not_found");
    }

    #[test]
    fn rejected_requests_keep_code_and_busy_details() {
        let quarantine = json!({"requestId":"req-1","reason":"outcome_unknown"});
        let holder = json!({"holder":"webview_interact","resources":["ui/window/main"]});
        let rejected = Response::rejected(
            "test".into(),
            &json!({"code":"resource_busy","stage":"acquiring","message":"held",
                "quarantined":true,"quarantines":[quarantine],"holders":[holder],
                "waitedMs":15000,"retryableBeforeDispatch":true}),
        );
        assert!(!rejected.requires_quarantine());
        let wire = serde_json::to_value(&rejected).unwrap();
        assert_eq!(wire["error"], "held");
        let outcome = &wire["outcome"];
        assert_eq!(outcome["execution"], "not_dispatched");
        assert_eq!(outcome["error"]["code"], "resource_busy");
        assert_eq!(outcome["error"]["stage"], "acquiring");
        assert_eq!(outcome["error"]["retryableBeforeDispatch"], true);
        assert_eq!(
            outcome["data"],
            json!({"quarantined":true,"quarantines":[quarantine],"holders":[holder],
                "waitedMs":15000})
        );
        let plain = Response::rejected(
            "test".into(),
            &json!({"code":"persistence_unavailable","stage":"acquiring","message":"Storage unavailable"}),
        );
        assert!(plain.outcome.unwrap().data.is_null());
    }

    #[test]
    fn only_an_unknown_outcome_with_a_possible_effect_quarantines() {
        let error = || WorkflowError::new("execution_failed", "executing", "partial effect");
        let mut lost_read = ExecutionOutcome::unknown(error());
        lost_read.effect = EffectStatus::None;
        for (outcome, quarantines) in [
            (ExecutionOutcome::unknown(error()), true),
            (lost_read, false),
            (
                ExecutionOutcome::failed(error(), EffectStatus::Possible),
                false,
            ),
            (
                ExecutionOutcome::failed(error(), EffectStatus::Confirmed),
                false,
            ),
            (ExecutionOutcome::failed(error(), EffectStatus::None), false),
            (ExecutionOutcome::not_dispatched(error()), false),
        ] {
            let label = format!("{:?}/{:?}", outcome.execution, outcome.effect);
            let response = Response::with_outcome("test".into(), outcome);
            assert_eq!(response.requires_quarantine(), quarantines, "{label}");
        }
    }

    #[test]
    fn ipc_monitor_accepts_legacy_default_and_explicit_window() {
        for (args, expected) in [
            (json!({"type":"ipc_monitor","action":"start"}), "main"),
            (
                json!({"type":"ipc_monitor","action":"start","windowId":"secondary"}),
                "secondary",
            ),
        ] {
            let Command::IpcMonitor { window_id, .. } = serde_json::from_value(args).unwrap()
            else {
                panic!("wrong command");
            };
            assert_eq!(window_id, expected);
        }
    }
}
