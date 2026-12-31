//! tauri-plugin-connector
//!
//! MCP-compatible Tauri plugin with reliable JS execution.
//!
//! **Key difference from `tauri-plugin-mcp-bridge`**: Does NOT rely on
//! `window.__TAURI__` for JS execution results. Uses an internal WebSocket
//! bridge instead. Additionally provides Tauri IPC commands so the frontend
//! can proactively push DOM snapshots for faster, more LLM-friendly access.
//!
//! ## Frontend Integration (optional, enhances DOM access)
//!
//! ```typescript
//! import { invoke } from '@tauri-apps/api/core';
//!
//! // Push current DOM to the plugin for LLM consumption
//! await invoke('plugin:connector|push_dom', {
//!   payload: {
//!     windowId: 'main',
//!     html: document.body.innerHTML.substring(0, 500000),
//!     textContent: document.body.innerText.substring(0, 200000),
//!     snapshot: snapshotResult.snapshot,
//!     snapshotMode: 'ai',
//!     refs: JSON.stringify(snapshotResult.refs),
//!     meta: JSON.stringify(snapshotResult.meta),
//!   },
//!   // With Tauri's isolation pattern, a call with `payload` alone is dropped.
//!   from: 'app',
//! });
//! ```

use serde::Deserialize;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::{AppHandle, Listener, Manager, Wry};

mod artifacts;
mod bridge;
mod capabilities;
pub(crate) mod capture;
mod handlers;
mod health;
mod identity;
mod mcp;
mod mcp_tool_schema;
mod mcp_tools;
mod net;
pub(crate) mod picker;
mod pid_file;
mod project;
mod protocol;
mod runtime;
pub(crate) mod screenshot;
mod server;
mod state;
mod webview_url;
mod workflow;

use bridge::Bridge;
use pid_file::{PidFacts, remove_own_pid_file, write_instance_file};
use server::Server;

/// Set once when the bridge starts; a single bridge exists per process (the
/// plugin has a `links` key, so only one instance can be registered).
static BRIDGE_HANDLE: std::sync::OnceLock<Bridge> = std::sync::OnceLock::new();
/// The discovery record this process wrote, removed on `RunEvent::Exit`.
static PID_FILE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
use state::{DomEntry, EventEntry, IpcEvent, LogEntry, PluginState, RuntimeEntry};

#[doc(hidden)]
pub fn __connector_mcp_tool_definitions() -> serde_json::Value {
    mcp_tools::tool_definitions()
}

const DEFAULT_BIND_ADDRESS: &str = "127.0.0.1";
const DEFAULT_PORT_RANGE: (u16, u16) = connector_client::ports::DEFAULT_WS_RANGE;
const DEFAULT_MCP_PORT_RANGE: (u16, u16) = connector_client::ports::DEFAULT_MCP_RANGE;

/// One listener's port plan after environment overrides (see
/// [`connector_client::ports`] for the precedence). An invalid range
/// variable is logged and skipped; an invalid exact variable is an error.
fn listener_plan(
    exact_var: &str,
    range_var: &str,
    builder_exact: Option<u16>,
    builder_range: Option<(u16, u16)>,
    default: (u16, u16),
) -> Result<connector_client::ports::PortPlan, String> {
    let (plan, invalid) = connector_client::ports::env_port(
        exact_var,
        range_var,
        builder_exact,
        builder_range,
        default,
    )?;
    if let Some(error) = invalid {
        eprintln!("[connector] ignoring {error}; using {}", plan.describe());
    }
    Ok(plan)
}

// ============ Tauri IPC Commands ============
// These are callable from the frontend via `invoke('plugin:connector|...')`

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushDomPayload {
    #[serde(default = "default_main")]
    window_id: String,
    html: String,
    #[serde(default)]
    text_content: String,
    #[serde(default)]
    snapshot: String,
    #[serde(default)]
    snapshot_mode: String,
    #[serde(default)]
    refs: String,
    #[serde(default)]
    meta: String,
}

fn default_main() -> String {
    "main".to_string()
}

#[tauri::command]
async fn push_dom(app: AppHandle, payload: PushDomPayload) -> Result<(), String> {
    let state = app.state::<PluginState>();

    let refs: state::RefMap =
        serde_json::from_str(&payload.refs).map_err(|e| format!("Invalid refs JSON: {e}"))?;
    let meta: state::SnapshotMeta = serde_json::from_str(&payload.meta).unwrap_or_default();

    state
        .push_dom(DomEntry {
            window_id: payload.window_id,
            html: payload.html,
            text_content: payload.text_content,
            snapshot: payload.snapshot,
            snapshot_mode: payload.snapshot_mode,
            refs,
            meta,
            timestamp: handlers::now_ms(),
            ..Default::default()
        })
        .await;

    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushLogsPayload {
    entries: Vec<LogEntryPayload>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogEntryPayload {
    level: String,
    message: String,
    timestamp: u64,
    #[serde(default = "default_main")]
    window_id: String,
}

#[tauri::command]
async fn push_logs(app: AppHandle, payload: PushLogsPayload) -> Result<(), String> {
    let state = app.state::<PluginState>();
    let entries: Vec<LogEntry> = payload
        .entries
        .into_iter()
        .map(|e| LogEntry {
            level: e.level,
            message: e.message,
            timestamp: e.timestamp,
            window_id: e.window_id,
        })
        .collect();

    state.push_logs(entries).await;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PointedElementPayload {
    element: serde_json::Value,
}

#[tauri::command]
async fn set_pointed_element(app: AppHandle, payload: PointedElementPayload) -> Result<(), String> {
    let state = app.state::<PluginState>();
    state.set_pointed_element(payload.element).await;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushIpcEventPayload {
    command: String,
    #[serde(default)]
    args: serde_json::Value,
    timestamp: u64,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

#[tauri::command]
async fn push_ipc_event(app: AppHandle, payload: PushIpcEventPayload) -> Result<(), String> {
    let state = app.state::<PluginState>();
    state
        .push_ipc_event(IpcEvent {
            command: payload.command,
            args: payload.args,
            timestamp: payload.timestamp,
            duration_ms: payload.duration_ms,
            error: payload.error,
        })
        .await;
    Ok(())
}

/// Bounded diagnostic roundtrip. It has no business-state effect.
#[tauri::command]
fn capture_self_test(nonce: String) -> Result<String, String> {
    if nonce.len() > 128 {
        Err("Capture self-test nonce exceeds limit".into())
    } else {
        Ok(nonce)
    }
}

/// Source labels come from Tauri's invoking WebView, never from page JSON.
#[tauri::command]
async fn push_capture_events(
    app: AppHandle,
    webview: tauri::Webview,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    if payload.to_string().len() > 262144 {
        return Err("Capture ingress payload limit exceeded".into());
    }
    let state = app.state::<PluginState>();
    Ok(state
        .capture
        .ingest(webview.label(), payload, &state.workflow))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushEventPayload {
    event: String,
    #[serde(default)]
    payload: serde_json::Value,
    timestamp: u64,
    #[serde(default = "default_main")]
    window_id: String,
}

#[tauri::command]
async fn push_event(app: AppHandle, payload: PushEventPayload) -> Result<(), String> {
    let state = app.state::<PluginState>();
    state
        .push_event(EventEntry {
            event: payload.event,
            payload: payload.payload,
            timestamp: payload.timestamp,
            window_id: payload.window_id,
        })
        .await;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PushRuntimePayload {
    kind: String,
    level: String,
    message: String,
    timestamp: u64,
    #[serde(default = "default_main")]
    window_id: String,
    #[serde(default)]
    data: serde_json::Value,
}

#[tauri::command]
async fn push_runtime(app: AppHandle, payload: PushRuntimePayload) -> Result<(), String> {
    let state = app.state::<PluginState>();
    state
        .push_runtime(RuntimeEntry {
            kind: payload.kind,
            level: payload.level,
            message: payload.message,
            timestamp: payload.timestamp,
            window_id: payload.window_id,
            data: payload.data,
        })
        .await;
    Ok(())
}

/// A page's own report that its document is usable. The bridge handshake says
/// the same earlier, unless the page's CSP blocks the bridge socket.
#[tauri::command]
fn page_ready(webview: tauri::Webview, key: String) {
    if let Some(bridge) = BRIDGE_HANDLE.get() {
        bridge.page_ready(webview.label(), &key);
    }
}

// ============ Webview events ============

/// Runs before any app script in every document: page state and the early
/// console buffer, the runtime bootstrap, and IPC capture, so calls made while
/// the page starts can be captured too.
fn document_start_script() -> String {
    format!(
        "{}\n{}\nif(window.top===window)({})(window);",
        bridge::early_init_script(),
        runtime::initialization_script(),
        include_str!("capture/page.js")
            .trim_end()
            .trim_end_matches(';')
    )
}

/// The window shows a new document, so what is kept about its page no longer
/// holds.
fn leave_page(state: &PluginState, label: &str) {
    state.capture.window_closed(label);
    state.picker.page_changed(label);
    state.dom_cache.page_started(label);
}

fn forget_window(state: &PluginState, label: &str) {
    state.capture.window_closed(label);
    state.picker.window_closed(label);
    state.dom_cache.window_closed(label);
}

fn on_run_event(app: &AppHandle, event: &tauri::RunEvent) {
    match event {
        tauri::RunEvent::Exit => {
            if let Some(path) = PID_FILE.get() {
                remove_own_pid_file(path, std::process::id());
            }
        }
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } => {
            identity::window_destroyed(label);
            if let Some(bridge) = BRIDGE_HANDLE.get() {
                bridge.window_destroyed(label);
            }
            if let Some(state) = app.try_state::<PluginState>() {
                forget_window(&state, label);
            }
        }
        tauri::RunEvent::WindowEvent { label, .. } => {
            if let Some(bridge) = BRIDGE_HANDLE.get() {
                bridge.window_changed(label);
            }
        }
        _ => {}
    }
}

/// The URL a window still shows when its webview is about to go to another
/// one. Only macOS needs it, and asks on the main thread, so there is no wait.
fn shown_url(webview: &tauri::Webview) -> Option<tauri::Url> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let window = webview.app_handle().get_webview_window(webview.label())?;
    webview_url::current(&window).ok()
}

/// `Started` means a new document was committed. `Finished` can come much
/// later: it waits for every image.
fn on_page_load(webview: &tauri::Webview, payload: &tauri::webview::PageLoadPayload<'_>) {
    let label = webview.label();
    let app = webview.app_handle();
    let bridge = BRIDGE_HANDLE.get();
    let started = matches!(payload.event(), tauri::webview::PageLoadEvent::Started);
    if started {
        match bridge {
            Some(bridge) => bridge.page_started(label),
            None => identity::page_navigation(label),
        }
        if let Some(state) = app.try_state::<PluginState>() {
            leave_page(&state, label);
        }
    } else {
        let silent = match bridge {
            Some(bridge) => bridge.page_finished(label),
            None => {
                identity::page_loaded(label);
                true
            }
        };
        if !silent {
            return;
        }
    }
    // The one-shot eval at setup/webview-created does not survive reloads or
    // navigations (e.g. dev-server full reloads), so inject into every
    // document, and again if it stayed silent until it finished; the
    // __CONNECTOR_BRIDGE__ guard makes this idempotent.
    if let Some(bridge) = bridge
        && identity::origin_allowed(app, payload.url())
    {
        let _ = webview.eval(bridge::bridge_init_script(bridge.port(), label));
        if !started {
            bridge.report_page_ready(label);
        }
    }
}

// ============ Plugin Builder ============

/// Plugin builder with configuration options.
pub struct ConnectorBuilder {
    bind_address: String,
    port: Option<u16>,
    port_range: Option<(u16, u16)>,
    mcp_port: Option<u16>,
    mcp_port_range: Option<(u16, u16)>,
    bridge_port: Option<u16>,
    mcp_enabled: bool,
    workflow_token: Option<String>,
    capture_preview_commands: Vec<String>,
    capture_preview_paths: Vec<String>,
    project_name: Option<String>,
}

fn capture_setting(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .take(50)
        .collect()
}

impl Default for ConnectorBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectorBuilder {
    pub fn new() -> Self {
        Self {
            bind_address: DEFAULT_BIND_ADDRESS.to_string(),
            port: None,
            port_range: None,
            mcp_port: None,
            mcp_port_range: None,
            bridge_port: None,
            mcp_enabled: true,
            workflow_token: std::env::var("TAURI_CONNECTOR_WORKFLOW_TOKEN").ok(),
            capture_preview_commands: capture_setting("TAURI_CONNECTOR_CAPTURE_PREVIEW_COMMANDS"),
            capture_preview_paths: capture_setting("TAURI_CONNECTOR_CAPTURE_PREVIEW_PATHS"),
            project_name: None,
        }
    }

    /// Set the bind address. Default: "127.0.0.1" (localhost only).
    /// Passing "0.0.0.0" exposes the debug connector to the network.
    pub fn bind_address(self, addr: &str) -> Self {
        Self {
            bind_address: addr.to_string(),
            ..self
        }
    }

    /// Set the inclusive port range for the WebSocket server. Default: 9555-9655.
    /// `TAURI_CONNECTOR_PORT` (exact) or `TAURI_CONNECTOR_PORT_RANGE`
    /// (`START-END`) in the app's environment override it.
    pub fn port_range(self, start: u16, end: u16) -> Self {
        Self {
            port_range: Some((start, end)),
            ..self
        }
    }

    /// Bind the WebSocket server on exactly `port` (0.17.7): if it is busy
    /// the connector does not start, with no fallback to a range. Wins over
    /// `TAURI_CONNECTOR_PORT` and every range.
    pub fn port(self, port: u16) -> Self {
        Self {
            port: Some(port),
            ..self
        }
    }

    /// Bind the embedded MCP server on exactly `port` (0.17.7), like
    /// [`Self::port`]. Wins over `TAURI_CONNECTOR_MCP_PORT`.
    pub fn mcp_port(self, port: u16) -> Self {
        Self {
            mcp_port: Some(port),
            ..self
        }
    }

    /// Bind the internal webview bridge on exactly `port` (0.17.7). Default
    /// range 9300-9400; also `TAURI_CONNECTOR_BRIDGE_PORT` (exact) and
    /// `TAURI_CONNECTOR_BRIDGE_PORT_RANGE`.
    pub fn bridge_port(self, port: u16) -> Self {
        Self {
            bridge_port: Some(port),
            ..self
        }
    }

    /// Name this app's project in `status`, the identity response, the PID
    /// file and MCP `initialize` (0.17.5+). Default: `productName`, then the
    /// app crate's package name, then its directory. Set it when two
    /// checkouts or apps would otherwise look alike; the CLI's `--project`
    /// (and `TAURI_CONNECTOR_PROJECT`) select by it.
    pub fn project_name(self, name: &str) -> Self {
        Self {
            project_name: Some(name.to_string()),
            ..self
        }
    }

    /// Set the inclusive port range for the embedded MCP HTTP server. Default: 9556-9656.
    /// `TAURI_CONNECTOR_MCP_PORT` (exact) or `TAURI_CONNECTOR_MCP_PORT_RANGE` override it.
    pub fn mcp_port_range(self, start: u16, end: u16) -> Self {
        Self {
            mcp_port_range: Some((start, end)),
            ..self
        }
    }

    /// Disable the embedded MCP server. Default: enabled.
    pub fn disable_mcp(self) -> Self {
        Self {
            mcp_enabled: false,
            ..self
        }
    }

    /// Enable authenticated workflows with a host-owned token (minimum 32 bytes).
    /// Legacy diagnostic tools retain their existing transport contract.
    pub fn workflow_token(mut self, token: impl Into<String>) -> Self {
        self.workflow_token = Some(token.into());
        self
    }

    /// Host allowlist for IPC command names whose redacted result previews may be captured.
    pub fn capture_preview_commands(mut self, commands: Vec<String>) -> Self {
        self.capture_preview_commands = commands;
        self
    }

    /// Host allowlist of JSON paths eligible for IPC preview extraction.
    pub fn capture_preview_paths(mut self, paths: Vec<String>) -> Self {
        self.capture_preview_paths = paths;
        self
    }

    /// Build the plugin.
    pub fn build(self) -> TauriPlugin<Wry> {
        let bind_address = self.bind_address;
        use connector_client::ports;
        // Resolved once at build; an invalid exact port keeps the connector
        // off rather than binding a guess.
        let plans = (|| {
            Ok::<_, String>((
                listener_plan(
                    ports::WS_PORT_VAR,
                    ports::WS_RANGE_VAR,
                    self.port,
                    self.port_range,
                    DEFAULT_PORT_RANGE,
                )?,
                listener_plan(
                    ports::MCP_PORT_VAR,
                    ports::MCP_RANGE_VAR,
                    self.mcp_port,
                    self.mcp_port_range,
                    DEFAULT_MCP_PORT_RANGE,
                )?,
                listener_plan(
                    ports::BRIDGE_PORT_VAR,
                    ports::BRIDGE_RANGE_VAR,
                    self.bridge_port,
                    None,
                    ports::DEFAULT_BRIDGE_RANGE,
                )?,
            ))
        })();
        let mcp_enabled = self.mcp_enabled;
        let workflow_token = self.workflow_token;
        let preview_commands = self.capture_preview_commands;
        let preview_paths = self.capture_preview_paths;
        if let Some(name) = self.project_name.as_deref() {
            project::set_explicit_name(name);
        }

        PluginBuilder::<Wry>::new("connector")
            .js_init_script(document_start_script())
            .on_webview_ready(|webview| {
                identity::window_instance_id(webview.label());
            })
            .on_event(on_run_event)
            .invoke_handler(tauri::generate_handler![
                push_dom,
                push_logs,
                set_pointed_element,
                push_ipc_event,
                push_capture_events,
                capture_self_test,
                push_event,
                push_runtime,
                page_ready,
            ])
            .on_navigation(|webview, url| {
                if let Some(bridge) = BRIDGE_HANDLE.get() {
                    bridge.navigation_requested(webview.label(), url, shown_url(webview).as_ref());
                }
                true
            })
            .on_page_load(on_page_load)
            .setup(move |app, _api| {
                if bind_address == "0.0.0.0" || bind_address == "::" {
                    eprintln!(
                        "[connector][security] Remote debug exposed on {bind_address}; prefer 127.0.0.1 unless this is intentional"
                    );
                }
                identity::app_instance_id();
                identity::started_at();
                let application_directory = app.path().app_data_dir();
                let workflow_storage_available = application_directory.is_ok();
                let log_dir = application_directory
                    .unwrap_or_else(|_| std::env::temp_dir())
                    .join(".tauri-connector");

                let plugin_state = match PluginState::new(log_dir.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[connector] Failed to init log dir: {e}, falling back to temp dir");
                        let mut fallback = PluginState::new(std::env::temp_dir().join(".tauri-connector"))
                            .expect("temp dir should be writable");
                        // Logging fallback must never create a fresh workflow identity namespace.
                        fallback.workflow = std::sync::Arc::new(workflow::WorkflowService::new(log_dir.join("workflow")));
                        fallback
                    }
                };
                if !workflow_storage_available {plugin_state.workflow.disable_storage();}
                plugin_state.workflow.set_token(workflow_token.clone());
                plugin_state.capture.set_preview_commands(preview_commands);
                plugin_state.capture.set_preview_paths(preview_paths);
                app.manage(plugin_state.clone());

                let handle = app.clone();
                // Shared by every running instance of this app.
                let base_dir = log_dir;
                let instance_dir = plugin_state.log_dir.clone();
                let late_arbiter = plugin_state.workflow.resources.clone();

                tauri::async_runtime::spawn(async move {
                    // A connector that cannot start still leaves a PID file
                    // saying so, instead of a stale one from an earlier run
                    // that points at whichever app now owns the port.
                    let record_failure = |error: &str, ws_port: u16| {
                        let config = handle.config();
                        if let Some(path) = write_instance_file(
                            PidFacts {
                                ws_port,
                                mcp_port: None,
                                mcp_port_source: None,
                                bridge_port: 0,
                                startup_error: Some(error),
                            },
                            &config.product_name.clone().unwrap_or_default(),
                            &config.identifier,
                            project::current(&handle),
                            &base_dir,
                            &instance_dir,
                        ) {
                            let _ = PID_FILE.set(path);
                        }
                    };
                    let (port_plan, mcp_port_plan, bridge_port_plan) = match plans {
                        Ok(plans) => plans,
                        Err(e) => {
                            eprintln!("[connector] Not starting: {e}");
                            record_failure(&e, 0);
                            return;
                        }
                    };
                    let requested_ws_port = if port_plan.exact.is_some() { port_plan.start } else { 0 };
                    // 0.17.8: try the ports this app bound last time first, so
                    // apps sharing the default ranges keep their ports.
                    let remember_ports = workflow_storage_available
                        && net::remember_ports_enabled(std::env::var(connector_client::ports::REMEMBER_PORTS_VAR).ok().as_deref());
                    let remembered = if remember_ports { net::RememberedPorts::load(&base_dir) } else { net::RememberedPorts::default() };
                    let port_plan = port_plan.with_preferred(remembered.ws);
                    let mcp_port_plan = mcp_port_plan.with_preferred(remembered.mcp);
                    // 1. Start internal bridge (JS <-> plugin via WebSocket)
                    let bridge = match Bridge::start_on(&bridge_port_plan) {
                        Ok(b) => b,
                        Err(e) => {
                            eprintln!("[connector] Failed to start bridge: {e}");
                            record_failure(&format!("bridge: {e}"), requested_ws_port);
                            return;
                        }
                    };

                    // 1a. Results that arrive after a timeout settle their quarantine.
                    bridge.set_late_settlement_hook(std::sync::Arc::new(move |request_id, outcome| {
                        if late_arbiter.settle_late(request_id, outcome) {
                            println!("[connector] Late result for {request_id} released its resource quarantine");
                        }
                    }));

                    // 1b. Capture follows a window into its new documents.
                    let capture_state = plugin_state.clone();
                    bridge.set_page_ready_hook(std::sync::Arc::new(move |label| {
                        let (state, label) = (capture_state.clone(), label.to_owned());
                        tauri::async_runtime::spawn(async move {
                            if let Some(bridge) = BRIDGE_HANDLE.get() {
                                state.capture.page_changed(&label, &state, bridge).await;
                            }
                        });
                    }));

                    // 1c. Set app handle on bridge for eval fallback
                    bridge.set_app_handle(handle.clone()).await;
                    let _ = BRIDGE_HANDLE.set(bridge.clone());

                    // 2. Inject bridge JS into all current webviews
                    for (label, window) in handle.webview_windows() {
                        let url = webview_url::current_async(&window, std::time::Duration::from_secs(2)).await;
                        if !url.is_ok_and(|url|identity::origin_allowed(&handle, &url)) { continue; }
                        let init_script = bridge::bridge_init_script(bridge.port(), &label);
                        if let Err(e) = window.eval(&init_script) {
                            eprintln!("[connector] Failed to inject bridge script: {e}");
                        }
                    }

                    // 3. Auto-inject into future webviews
                    let bridge_port = bridge.port();
                    let handle_for_event = handle.clone();
                    handle.listen("tauri://webview-created", move |_event| {
                        for (label, window) in handle_for_event.webview_windows() {
                            if !webview_url::current(&window).is_ok_and(|url|identity::origin_allowed(&handle_for_event, &url)) { continue; }
                            let script = bridge::bridge_init_script(bridge_port, &label);
                            let _ = window.eval(&script);
                        }
                    });

                    // 4. Shared app handle for both servers
                    let app_handle = std::sync::Arc::new(tokio::sync::Mutex::new(
                        Some(handle.clone()),
                    ));

                    // 5. Bind the external WebSocket server first, so a busy
                    // exact port stops startup before anything else listens.
                    let server = match Server::new(
                        &bind_address,
                        &port_plan,
                        bridge.clone(),
                        plugin_state.clone(),
                    ) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("[connector] Failed to create WS server: {e}");
                            record_failure(&format!("WebSocket server: {e}"), requested_ws_port);
                            return;
                        }
                    };

                    // 5a. Start embedded MCP HTTP server (if enabled)
                    let mut mcp_port_actual: Option<u16> = None;
                    if mcp_enabled {
                        match mcp::start(
                            &bind_address,
                            &mcp_port_plan,
                            bridge.clone(),
                            plugin_state.clone(),
                            app_handle.clone(),
                        )
                        .await
                        {
                            Ok(port) => {
                                mcp_port_actual = Some(port);
                                let config = handle.config();
                                println!(
                                    "[connector][mcp] MCP ready for '{}' — url: http://{}:{}/mcp (/sse legacy)",
                                    config.product_name.clone().unwrap_or_default(),
                                    bind_address,
                                    port,
                                );
                            }
                            Err(e) if mcp_port_plan.exact.is_some() => {
                                // An exact port is a contract: stop rather
                                // than run without the MCP the user pinned.
                                eprintln!("[connector][mcp] Not starting: {e}");
                                record_failure(&format!("MCP server: {e}"), requested_ws_port);
                                return;
                            }
                            Err(e) => {
                                eprintln!("[connector][mcp] Failed to start MCP server: {e}");
                            }
                        }
                    }

                    // 6. External WebSocket server (for CLI): bound before MCP.

                    let ws_port = server.port();
                    let config = handle.config();
                    println!(
                        "[connector] Plugin ready for '{}' ({}) — WS on {}:{}",
                        config.product_name.clone().unwrap_or_default(),
                        config.identifier,
                        bind_address,
                        ws_port,
                    );

                    if remember_ports {
                        remembered
                            .update(Some(ws_port), &port_plan, mcp_port_actual, &mcp_port_plan)
                            .save(&base_dir);
                    }

                    // 7. Write PID file so bun scripts can auto-discover ports
                    if let Some(path) = write_instance_file(
                        PidFacts {
                            ws_port,
                            mcp_port: mcp_port_actual,
                            mcp_port_source: mcp_port_actual.and(mcp_port_plan.exact.as_deref()),
                            bridge_port,
                            startup_error: None,
                        },
                        &config.product_name.clone().unwrap_or_default(),
                        &config.identifier,
                        project::current(&handle),
                        &base_dir,
                        &instance_dir,
                    ) {
                        let _ = PID_FILE.set(path);
                    }

                    server.set_app_handle(handle);

                    if let Err(e) = server.run(bind_address).await {
                        eprintln!("[connector] Server error: {e}");
                    }
                });

                Ok(())
            })
            .build()
    }
}

/// Initialize the plugin with default settings.
pub fn init() -> TauriPlugin<Wry> {
    ConnectorBuilder::new().build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent must not work with the cached DOM of a page that is gone.
    #[tokio::test]
    async fn the_cached_dom_does_not_outlive_its_page_or_window() {
        let dir = std::env::temp_dir().join(format!("connector-lib-{}", uuid::Uuid::new_v4()));
        let state = PluginState::new(dir.clone()).unwrap();
        let entry = DomEntry {
            window_id: "main".into(),
            snapshot: "- button".into(),
            ..Default::default()
        };
        state.push_dom(entry).await;
        let current = async || state.read_dom("main", false, |_| ()).await.is_some();
        assert!(current().await);
        leave_page(&state, "main");
        assert!(!current().await);
        assert!(
            state.get_dom("main").await.is_some(),
            "still shown on request"
        );
        forget_window(&state, "main");
        assert!(state.get_dom("main").await.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
