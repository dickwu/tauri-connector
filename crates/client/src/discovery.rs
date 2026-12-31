//! Discovery helpers for locating running tauri-connector instances.
//!
//! Records (`.connector.json` files) and the port range say where to look.
//! Only what a port answers says which app is there.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::ConnectorError;
use crate::identity::{checkouts, is_other_checkout, workspace_matches, AppIdentity};
use crate::project::{cwd_project_root, is_other_project, same_dir, ProjectFacts, PROJECT_ENV};
use futures_util::future::join_all;
use futures_util::{stream, SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_HOST: &str = "127.0.0.1";
const PID_FILE_ENV: &str = "TAURI_CONNECTOR_PID_FILE";

/// How long an app may take to say who it is.
const ANSWER_WAIT_MS: u64 = 1_500;
/// The same for each port of a scan of this machine, where nothing delays the
/// answer.
const SCAN_WAIT_MS: u64 = 250;
/// Windows retries a refused connection until the wait is over, so ports
/// asked one after the other add up.
const SCAN_PARALLEL: usize = 64;

/// Name of the record the plugin writes, unless another running instance has
/// it (see [`record_files`]).
pub const RECORD_FILE: &str = ".connector.json";

/// Connector instance metadata written by the plugin into `.connector.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectorInstance {
    pub pid: u32,
    pub ws_port: u16,
    pub mcp_port: Option<u16>,
    /// Exact MCP pin from the plugin's port plan. Absent for ranges and older plugins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_port_source: Option<String>,
    pub bridge_port: Option<u16>,
    pub app_name: Option<String>,
    pub app_id: Option<String>,
    pub app_instance_id: Option<String>,
    pub log_dir: Option<PathBuf>,
    pub exe: Option<PathBuf>,
    pub started_at: Option<u64>,
    #[serde(skip_deserializing)]
    pub pid_file: PathBuf,
    /// Project the app belongs to (plugins 0.17.5+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_package: Option<String>,
    /// Set (plugins 0.17.8+) when the app is running but its connector did
    /// not start, e.g. an exact port was in use. Such a file names no
    /// endpoint; `ws_port` is the port it tried (0 when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_error: Option<String>,
}

impl ConnectorInstance {
    /// Snapshot directory used by the plugin.
    pub fn snapshots_dir(&self) -> PathBuf {
        self.log_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join(format!("tauri-connector-{}", self.pid)))
            .join("snapshots")
    }
}

/// Discovery inputs shared by CLI and standalone MCP server.
#[derive(Debug, Clone)]
pub struct ConnectionOptions {
    pub cwd: PathBuf,
    /// Without a `port`, the app is looked for in this host's port range.
    pub host: Option<String>,
    pub port: Option<u16>,
    pub app_id: Option<String>,
    pub app_instance_id: Option<String>,
    pub pid_file: Option<PathBuf>,
    /// Allow attaching to a port-scanned app that does not match the app a
    /// stale `.connector.json` names (`--any-app`, `TAURI_CONNECTOR_ANY_APP=1`).
    pub allow_unrelated_app: bool,
    /// Only connect to an app of this project (`--project`,
    /// `TAURI_CONNECTOR_PROJECT`); see [`crate::project::ProjectFacts::matches`].
    pub project: Option<String>,
}

impl ConnectionOptions {
    pub fn from_current_dir() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            host: None,
            port: None,
            app_id: None,
            app_instance_id: None,
            pid_file: None,
            allow_unrelated_app: false,
            project: None,
        }
    }
}

/// Environment opt-in for attaching to an unrelated app (see
/// [`ConnectionOptions::allow_unrelated_app`]).
pub const ANY_APP_ENV: &str = "TAURI_CONNECTOR_ANY_APP";

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

/// An environment variable. An empty one counts as unset.
pub fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// [`env_value`] for a path, which need not be Unicode.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The token an app's host may require for identity and inspection.
pub fn workflow_token() -> Option<String> {
    env_value("TAURI_CONNECTOR_WORKFLOW_TOKEN")
}

/// A `.connector.json` near the working directory whose app is gone or no
/// longer answers as the process it recorded.
#[derive(Debug, Clone)]
pub struct StaleRecord {
    pub instance: ConnectorInstance,
    pub reason: String,
}

fn describe_record(instance: &ConnectorInstance) -> String {
    let name = instance.app_name.as_deref().unwrap_or("unnamed app");
    match instance.app_id.as_deref() {
        Some(id) => format!("{name} ({id})"),
        None => name.to_string(),
    }
}

/// Decide what a stale record allows when nothing in this workspace matched:
/// only the app it describes, restarted, or anything with the opt-in.
/// `Ok(None)` means "no stale record applies; continue as before".
pub fn stale_record_gate(
    stale: &[StaleRecord],
    others: &[ResolvedConnection],
    allow_unrelated_app: bool,
) -> Result<Option<Vec<ResolvedConnection>>, String> {
    if stale.is_empty() || allow_unrelated_app {
        return Ok(None);
    }
    // An app that moved away leaves its ignored build output behind, with its
    // record. That still says which app it is, but no longer where.
    let has_manifest = |root: &&Path| {
        root.join("src-tauri/Cargo.toml").is_file() || root.join("Cargo.toml").is_file()
    };
    let recorded: Vec<_> = stale
        .iter()
        .map(|record| {
            let facts = ProjectFacts::of(None, Some(&record.instance));
            ProjectFacts {
                root: facts.root.filter(has_manifest),
                ..facts
            }
        })
        .collect();
    let (same_app, unrelated): (Vec<_>, Vec<_>) = others.iter().cloned().partition(|candidate| {
        let running = ProjectFacts::of(candidate.identity.as_ref(), None);
        recorded.iter().any(|app| app.same_app(&running))
    });
    if !same_app.is_empty() {
        return Ok(Some(same_app));
    }
    let records = stale
        .iter()
        .map(|record| {
            format!(
                "{} records {} pid {} on port {}, but {}",
                record.instance.pid_file.display(),
                describe_record(&record.instance),
                record.instance.pid,
                record.instance.ws_port,
                record.reason
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let found = if unrelated.is_empty() {
        "no running app with that identity was found".to_string()
    } else {
        let apps = unrelated
            .iter()
            .map(|candidate| {
                let identity = candidate.identity.as_ref();
                let id = identity.map(|i| i.app_id.as_str()).unwrap_or("?");
                let mut app = match identity.and_then(|identity| identity.app_name.as_deref()) {
                    Some(name) => format!("{name} ({id})"),
                    None => id.to_string(),
                };
                if let Some(root) = identity.and_then(|identity| identity.project_root.as_ref()) {
                    app.push_str(&format!(" from {}", root.display()));
                }
                format!(
                    "{app} pid {} on port {}",
                    identity.map(|i| i.pid).unwrap_or(0),
                    candidate.port
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("a port scan found a different app instead and did not attach to it: {apps}")
    };
    let choose = unrelated
        .first()
        .map(|candidate| {
            format!(
                "; to use the other app pass --app-id {} or --port {}",
                candidate
                    .identity
                    .as_ref()
                    .map(|i| i.app_id.as_str())
                    .unwrap_or("?"),
                candidate.port
            )
        })
        .unwrap_or_default();
    Err(format!(
        "stale_pid_file: {records}; {found}. Start the app again (it rewrites the record) or delete the stale file{choose}, or set {ANY_APP_ENV}=1 (CLI: --any-app) to attach to any single running app"
    ))
}

/// How the active connection was resolved.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionSource {
    Explicit,
    Env,
    PidFile,
    PortScan,
}

/// Resolved WebSocket endpoint plus optional instance metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedConnection {
    pub host: String,
    pub port: u16,
    pub source: ConnectionSource,
    pub instance: Option<ConnectorInstance>,
    pub identity: Option<AppIdentity>,
}

/// Status for one discovered PID file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub instance: ConnectorInstance,
    pub pid_alive: bool,
    pub ws_reachable: bool,
    /// The endpoint answered but refused the identity handshake because the
    /// host requires a workflow token the client did not supply. Such an
    /// instance is alive, not stale.
    #[serde(default)]
    pub unauthorized: bool,
    /// The endpoint answers but its plugin predates the identity handshake
    /// (before 0.16.0). It is alive and reachable with `--port`, not stale.
    #[serde(default)]
    pub legacy_plugin: bool,
    pub stale: bool,
    pub error: Option<String>,
    /// What the endpoint reported about itself, when it answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<AppIdentity>,
    /// Project name, or `unknown project` for plugins before 0.17.5.
    #[serde(default)]
    pub project: String,
}

/// `plugin=` label for status output; older plugins do not report a version.
pub fn plugin_version_label(identity: Option<&AppIdentity>) -> String {
    match identity.and_then(|identity| identity.plugin_version.as_deref()) {
        Some(version) => version.to_string(),
        None if identity.is_some() => "<0.17.5 (unreported)".to_string(),
        None => "?".to_string(),
    }
}

// Only used to disambiguate a stale record: a PID can have been reassigned
// to an unrelated executable. A failed lookup proves nothing.
#[cfg(target_os = "macos")]
fn process_exe(pid: u32) -> Option<PathBuf> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    let path = PathBuf::from(std::str::from_utf8(&output.stdout).ok()?.trim_end());
    (output.status.success() && path.is_absolute()).then_some(path)
}

#[cfg(target_os = "linux")]
fn process_exe(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_exe(_: u32) -> Option<PathBuf> {
    None
}

impl InstanceStatus {
    /// Whether to list this instance in `status`. Keep unknown processes
    /// and never interpret a remote PID on this machine.
    pub fn still_running(&self, host: &str) -> bool {
        if !self.pid_alive || !self.stale || !is_local(host) {
            return self.pid_alive;
        }
        let Some(exe) = &self.instance.exe else {
            return true;
        };
        process_exe(self.instance.pid).is_none_or(|actual| {
            actual.file_name() == exe.file_name()
                || actual.to_string_lossy().ends_with(" (deleted)")
        })
    }

    /// Human label: `ready`, `unauthorized`, `legacy_plugin`, `unresponsive`
    /// (app running, no answer in time), `failed` (app running, connector not
    /// started) or `stale`.
    pub fn state(&self) -> &'static str {
        if self.pid_alive && self.instance.startup_error.is_some() {
            "failed"
        } else if self.stale {
            "stale"
        } else if self.unauthorized {
            "unauthorized"
        } else if self.legacy_plugin {
            "legacy_plugin"
        } else if !self.ws_reachable {
            "unresponsive"
        } else {
            "ready"
        }
    }
}

/// The row of an app that was found by its port alone, unless one of
/// `statuses` is about it. Its `instance.pid_file` is empty.
///
/// Public only for the released 0.17 CLI; make it private with 0.18.
#[doc(hidden)]
pub fn port_scan_status(
    resolved: &ResolvedConnection,
    statuses: &[InstanceStatus],
) -> Option<InstanceStatus> {
    let listed = statuses
        .iter()
        .any(|s| s.instance.ws_port == resolved.port && !s.stale);
    if listed {
        return None;
    }
    Some(scanned_status(resolved.port, resolved.identity.as_ref()?))
}

/// Rows for the apps that answer in the port range, except on `known` ports.
async fn scan_ports(host: &str, known: &HashSet<u16>, wait_ms: u64) -> Vec<InstanceStatus> {
    let ports = crate::ports::ws_scan_range().filter(|port| !known.contains(port));
    let mut rows = stream::iter(ports)
        .map(|port| async move { (port, identify_port(host, port, wait_ms).await) })
        .buffer_unordered(SCAN_PARALLEL)
        .filter_map(|(port, answer)| async move {
            match answer {
                Ok(identity) => Some(scanned_status(port, &identity)),
                Err(error) if error.code() == "unauthorized" => {
                    Some(unauthorized_scan_status(port))
                }
                Err(_) => None,
            }
        })
        .collect::<Vec<_>>()
        .await;
    rows.sort_by_key(|row| row.instance.ws_port);
    rows
}

/// A port-scan row for an app that refused identity (it needs a workflow
/// token), so `status` does not claim that nothing runs.
fn unauthorized_scan_status(port: u16) -> InstanceStatus {
    InstanceStatus {
        instance: ConnectorInstance {
            pid: 0,
            ws_port: port,
            mcp_port: None,
            mcp_port_source: None,
            bridge_port: None,
            app_name: None,
            app_id: None,
            app_instance_id: None,
            log_dir: None,
            exe: None,
            started_at: None,
            pid_file: PathBuf::new(),
            project_name: None,
            project_root: None,
            cargo_package: None,
            startup_error: None,
        },
        pid_alive: true,
        ws_reachable: true,
        unauthorized: true,
        legacy_plugin: false,
        stale: false,
        error: Some(format!("unauthorized: {UNAUTHORIZED_HINT}")),
        project: crate::project::UNKNOWN_PROJECT.to_string(),
        identity: None,
    }
}

/// Who an app is, by its record alone.
fn recorded_identity(record: &ConnectorInstance) -> AppIdentity {
    AppIdentity {
        app_instance_id: record.app_instance_id.clone().unwrap_or_default(),
        app_id: record.app_id.clone().unwrap_or_default(),
        pid: record.pid,
        app_name: record.app_name.clone(),
        project_name: record.project_name.clone(),
        project_root: record.project_root.clone(),
        cargo_package: record.cargo_package.clone(),
        ..AppIdentity::default()
    }
}

fn scanned_status(port: u16, identity: &AppIdentity) -> InstanceStatus {
    InstanceStatus {
        instance: ConnectorInstance {
            pid: identity.pid,
            ws_port: port,
            mcp_port: None,
            mcp_port_source: None,
            bridge_port: None,
            app_name: identity.app_name.clone(),
            app_id: Some(identity.app_id.clone()),
            app_instance_id: Some(identity.app_instance_id.clone()),
            log_dir: identity.log_dir.clone(),
            exe: None,
            started_at: Some(identity.started_at),
            pid_file: PathBuf::new(),
            project_name: identity.project_name.clone(),
            project_root: identity.project_root.clone(),
            cargo_package: identity.cargo_package.clone(),
            startup_error: None,
        },
        pid_alive: true,
        ws_reachable: true,
        unauthorized: false,
        legacy_plugin: false,
        stale: false,
        error: None,
        project: ProjectFacts::of(Some(identity), None).label(),
        identity: Some(identity.clone()),
    }
}

/// The row of a record, given what its port answered. What answers as
/// another process gets a row of its own.
fn record_status(
    record: ConnectorInstance,
    pid_alive: bool,
    answer: Option<&Result<AppIdentity, ConnectorError>>,
) -> InstanceStatus {
    let mut identity = None;
    let mut unauthorized = false;
    let mut legacy_plugin = false;
    let mut silent = false;
    let error = if !pid_alive {
        Some(format!("process {} is not running", record.pid))
    } else if let Some(failure) = &record.startup_error {
        // Whatever answers on the port it tried is another app.
        Some(format!("its connector did not start ({failure})"))
    } else {
        match answer {
            Some(Ok(app)) if validate_identity(app, None, None, Some(&record)).is_ok() => {
                identity = Some(app.clone());
                None
            }
            Some(Ok(app)) => Some(format!(
                "port {} now answers as {} pid {}",
                record.ws_port, app.app_id, app.pid
            )),
            Some(Err(error)) if error.code() == "unauthorized" => {
                unauthorized = true;
                Some(format!("unauthorized: {UNAUTHORIZED_HINT}"))
            }
            Some(Err(error)) if error.code() == "capability_unavailable" => {
                legacy_plugin = true;
                Some(error.to_string())
            }
            Some(Err(error)) if error.is_silence() => {
                silent = true;
                Some(format!(
                    "the app runs but did not answer within {} s. It may be paused in a debugger, or the machine may be busy. Try again",
                    ANSWER_WAIT_MS as f64 / 1_000.0
                ))
            }
            Some(Err(error)) => Some(format!("its endpoint does not answer ({error})")),
            None => None,
        }
    };
    let ws_reachable = identity.is_some() || unauthorized || legacy_plugin;
    InstanceStatus {
        project: ProjectFacts::of(identity.as_ref(), Some(&record)).label(),
        instance: record,
        pid_alive,
        ws_reachable,
        unauthorized,
        legacy_plugin,
        stale: !ws_reachable && !silent,
        error,
        identity,
    }
}

/// Minimum plugin release that answers the identity handshake used by
/// `--app-id`, `--app-instance-id` and `--pid-file` routing.
pub const IDENTITY_PLUGIN_VERSION: &str = "0.16.0";

fn legacy_plugin_error(ports: &[u16]) -> String {
    let port = ports[0];
    format!(
        "capability_unavailable: running app on port(s) {ports:?} uses a tauri-plugin-connector older than {IDENTITY_PLUGIN_VERSION} that cannot report its app identity, so --app-id/--app-instance-id/--pid-file cannot verify it; upgrade the host app's tauri-plugin-connector (0.17.2 or later recommended), or pass --port {port} to connect without identity verification"
    )
}

/// True when the endpoint answers `bridge_status` but advertises no inspection
/// protocol, i.e. a plugin that predates the identity handshake. Such plugins
/// reply to unknown commands with id `unknown`, so the identity request itself
/// only times out.
pub async fn is_legacy_plugin(host: &str, port: u16, timeout_ms: u64) -> bool {
    let probe = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        let mut client = crate::ConnectorClient::new();
        client.connect(host, port).await?;
        client
            .send_with_timeout(json!({"type":"bridge_status"}), timeout_ms)
            .await
    })
    .await;
    matches!(probe, Ok(Ok(status)) if status.is_object() && status.get("inspectionProtocolVersion").is_none())
}

const UNAUTHORIZED_HINT: &str = "the app requires a workflow token; set TAURI_CONNECTOR_WORKFLOW_TOKEN to the host's token, or pass --port to connect without identity verification";

/// Ask `port` who serves it.
async fn identify_port(
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> Result<AppIdentity, ConnectorError> {
    let limit = Duration::from_millis(timeout_ms);
    let deadline = Instant::now() + limit;
    let mut client = crate::ConnectorClient::new();
    client.open_within(host, port, limit).await?;
    let left = deadline.saturating_duration_since(Instant::now());
    let answer = client.identify(None, left).await;
    answer.map_err(|error| {
        if error.code() != "outcome_unknown" {
            return error;
        }
        let text = format!("identity_unavailable: {host}:{port} did not say which app it serves");
        // Or it closed the connection.
        if client.is_connected() {
            ConnectorError::silence(&text)
        } else {
            ConnectorError::parse(&text)
        }
    })
}

/// [`identify_port`] for a port an app is known to have used. A plugin too
/// old to say who it is counts as `capability_unavailable`.
async fn identify_app(host: &str, port: u16) -> Result<AppIdentity, ConnectorError> {
    let answer = identify_port(host, port, ANSWER_WAIT_MS).await;
    let maybe_legacy = answer
        .as_ref()
        .is_err_and(|error| !matches!(error.code(), "connection_failed" | "unauthorized"));
    if maybe_legacy && is_legacy_plugin(host, port, ANSWER_WAIT_MS).await {
        return Err(ConnectorError::parse(&legacy_plugin_error(&[port])));
    }
    answer
}

/// What ties an app to the working directory, weakest first. A deeper
/// directory is a closer tie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tie {
    None,
    /// Its project is in the same git checkout.
    Checkout,
    /// A record near the working directory describes it, e.g. from the repo
    /// root while the app runs in `src-tauri`.
    Record,
    /// It was started in a directory that contains the working directory.
    Workspace(usize),
    /// Its project contains the working directory.
    Project(usize),
}

/// Instances found so far, as status rows.
#[derive(Default)]
struct Found {
    /// Described by a record near the working directory.
    near: Vec<InstanceStatus>,
    /// Described by a record in their app data directory: apps outside a
    /// `target/` directory, such as packaged bundles launched with `open`.
    app_data: Vec<InstanceStatus>,
    /// Described by no record, only found by asking a port.
    scanned: Vec<InstanceStatus>,
    asked: HashSet<u16>,
}

impl Found {
    fn into_rows(self) -> Vec<InstanceStatus> {
        let mut rows = self.near;
        rows.extend(self.app_data);
        rows.sort_by_key(|row| std::cmp::Reverse(row.instance.started_at.unwrap_or(0)));
        rows.extend(self.scanned);
        rows
    }
}

/// What the caller asked for, completed from the environment.
struct Request {
    cwd: PathBuf,
    /// The Tauri project the working directory belongs to; unknown for an app
    /// on another machine, whose paths mean nothing here.
    cwd_root: Option<PathBuf>,
    /// The git checkout it is in.
    checkout: Option<PathBuf>,
    home: Option<PathBuf>,
    host: String,
    /// `host` is this machine, so its records and process ids apply.
    local: bool,
    /// Connect to exactly this port instead of looking for an app.
    port: Result<Option<u16>, String>,
    source: ConnectionSource,
    app_id: Option<String>,
    instance_id: Option<String>,
    project: Option<String>,
    pid_file: Option<PathBuf>,
    any_app: bool,
}

impl Request {
    fn new(opts: ConnectionOptions) -> Self {
        // The released 0.17 CLI passes on an empty variable.
        let named_host = opts.host.filter(|host| !host.trim().is_empty());
        let source = if named_host.is_some() || opts.port.is_some() {
            ConnectionSource::Explicit
        } else {
            ConnectionSource::Env
        };
        let port = match opts.port {
            Some(port) => Ok(Some(port)),
            None => env_value("TAURI_CONNECTOR_PORT")
                .map(|port| port.trim().parse())
                .transpose()
                .map_err(|_| "invalid_arguments: invalid TAURI_CONNECTOR_PORT".to_string()),
        };
        let host = named_host
            .or_else(|| env_value("TAURI_CONNECTOR_HOST"))
            .unwrap_or_else(|| DEFAULT_HOST.into());
        let local = is_local(&host);
        Self {
            cwd_root: cwd_project_root(&opts.cwd).filter(|_| local),
            checkout: checkout_of(&opts.cwd),
            cwd: opts.cwd,
            home: std::env::home_dir().and_then(|home| home.canonicalize().ok()),
            host,
            local,
            port,
            source,
            app_id: opts.app_id.or_else(|| env_value("TAURI_CONNECTOR_APP_ID")),
            instance_id: opts
                .app_instance_id
                .or_else(|| env_value("TAURI_CONNECTOR_APP_INSTANCE_ID")),
            project: opts
                .project
                .or_else(|| env_value(PROJECT_ENV))
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty()),
            pid_file: opts.pid_file.or_else(|| env_path(PID_FILE_ENV)),
            any_app: opts.allow_unrelated_app || env_flag(ANY_APP_ENV),
        }
    }

    /// The port to use as is, if the caller named one.
    fn exact_port(&self) -> Result<Option<u16>, String> {
        for identifier in [&self.app_id, &self.instance_id, &self.project]
            .into_iter()
            .flatten()
        {
            if identifier.is_empty()
                || identifier.len() > 256
                || identifier.chars().any(char::is_control)
            {
                return Err("invalid_arguments: malformed application identifier".into());
            }
        }
        match self.port.clone()? {
            Some(0) => Err("invalid_arguments: port must be nonzero".into()),
            port => Ok(port),
        }
    }

    fn constrained(&self) -> bool {
        self.app_id.is_some()
            || self.instance_id.is_some()
            || self.pid_file.is_some()
            || self.project.is_some()
    }

    /// The app on exactly `port`. Without constraints it need not say who it
    /// is: its plugin may be too old, or its host may want a token.
    async fn endpoint(&self, port: u16) -> Result<ResolvedConnection, String> {
        let answer = if self.constrained() {
            identify_app(&self.host, port).await
        } else {
            identify_port(&self.host, port, ANSWER_WAIT_MS).await
        };
        let identity = match answer {
            Ok(identity) => Some(identity),
            Err(error) if self.constrained() || error.code() == "connection_failed" => {
                return Err(error.into());
            }
            Err(_) => {
                ping_ws(&self.host, port, ANSWER_WAIT_MS).await?;
                None
            }
        };
        if let Some(identity) = &identity {
            validate_identity(
                identity,
                self.app_id.as_deref(),
                self.instance_id.as_deref(),
                None,
            )?;
            if let Some(path) = &self.pid_file {
                let record = read_instance_file(path)
                    .ok_or("app_not_found: explicit PID file unavailable")?;
                validate_identity(identity, None, None, Some(&record))?;
            }
            if let Some(selector) = &self.project {
                let facts = ProjectFacts::of(Some(identity), None);
                if !facts.matches(selector) {
                    return Err(format!(
                        "project_mismatch: port {port} serves {}, not project '{selector}'",
                        describe_project(&facts)
                    ));
                }
            }
        }
        Ok(ResolvedConnection {
            host: self.host.clone(),
            port,
            source: self.source.clone(),
            instance: None,
            identity,
        })
    }

    /// Read the records and ask each one's port who serves it, all at once.
    async fn ask_records(&self) -> Found {
        let app_id = self.app_id.as_deref();
        let near = discover_instances(&self.cwd, app_id, self.pid_file.as_deref());
        let app_data = if self.local && self.pid_file.is_none() {
            app_data_instances(app_id)
        } else {
            Vec::new()
        };
        let alive = |record: &ConnectorInstance| !self.local || pid_is_alive(record.pid);
        let asked: HashSet<u16> = near
            .iter()
            .chain(&app_data)
            .filter(|record| record.startup_error.is_none() && alive(record))
            .map(|record| record.ws_port)
            .collect();
        let host = &self.host;
        let answers: HashMap<u16, _> = join_all(
            asked
                .iter()
                .map(|&port| async move { (port, identify_app(host, port).await) }),
        )
        .await
        .into_iter()
        .collect();
        let row = |record: ConnectorInstance| {
            let pid_alive = alive(&record);
            let answer = answers.get(&record.ws_port);
            record_status(record, pid_alive, answer)
        };
        let mut found = Found {
            near: near.into_iter().map(row).collect(),
            app_data: app_data.into_iter().map(row).collect(),
            scanned: Vec::new(),
            asked,
        };
        if self.pid_file.is_some() {
            return found;
        }
        if !self.local {
            // The rest are records of apps on this machine.
            found.near.retain(|row| row.ws_reachable);
        }
        // An app can have taken over the port of a record.
        let described: HashSet<u16> = found
            .near
            .iter()
            .chain(&found.app_data)
            .filter(|row| row.identity.is_some())
            .map(|row| row.instance.ws_port)
            .collect();
        for (port, answer) in &answers {
            match answer {
                Ok(identity) if !described.contains(port) => {
                    found.scanned.push(scanned_status(*port, identity));
                }
                _ => {}
            }
        }
        found
    }

    /// Ask the ports of the scan range that no record led to.
    async fn scan(&self, found: &mut Found) {
        let wait_ms = if self.local {
            SCAN_WAIT_MS
        } else {
            ANSWER_WAIT_MS
        };
        let mut rows = scan_ports(&self.host, &found.asked, wait_ms).await;
        found.scanned.append(&mut rows);
        found.scanned.sort_by_key(|row| row.instance.ws_port);
    }

    /// How deep `dir` is, if it contains the working directory. The root and
    /// the home directory contain every project and tie none to an app: one
    /// opened from Finder or a desktop menu runs there.
    fn depth_above(&self, dir: &Path) -> Option<usize> {
        if !workspace_matches(&self.cwd, dir) {
            return None;
        }
        let dir = dir.canonicalize().ok()?;
        let above_home = self
            .home
            .as_ref()
            .is_some_and(|home| home.starts_with(&dir));
        (dir.parent().is_some() && !above_home).then(|| dir.components().count())
    }

    fn tie(&self, identity: &AppIdentity, record: &ConnectorInstance, near: bool) -> Tie {
        let root = ProjectFacts::of(Some(identity), Some(record)).root;
        let checkout = root.zip(self.checkout.as_deref());
        // Several projects can share a `target/` directory or the directory
        // their apps start in, and one can lie inside another.
        if is_other_project(self.cwd_root.as_deref(), root)
            || checkout.is_some_and(|(root, here)| is_other_checkout(root, here))
        {
            return Tie::None;
        }
        if let Some(depth) = root.and_then(|root| self.depth_above(root)) {
            return Tie::Project(depth);
        }
        let workspace = identity.workspace_path.as_deref();
        if let Some(depth) = workspace.and_then(|dir| self.depth_above(dir)) {
            return Tie::Workspace(depth);
        }
        let in_checkout = |(root, here): (&Path, &Path)| {
            self.depth_above(here).is_some() && workspace_matches(root, here)
        };
        if near {
            Tie::Record
        } else if checkout.is_some_and(in_checkout) {
            Tie::Checkout
        } else {
            Tie::None
        }
    }

    /// Pick the app the caller means, or say why none can be picked.
    fn choose(&self, found: &Found) -> Result<ResolvedConnection, String> {
        let mut candidates: Vec<(Tie, ResolvedConnection)> = Vec::new();
        // Apps whose project the selector ruled out, for the error message.
        let mut other_projects = Vec::new();
        let mut unauthorized_ports = Vec::new();
        let mut legacy_ports = Vec::new();
        let mut unauthorized_elsewhere = Vec::new();
        // Records near the working directory whose app is dead or replaced.
        let mut stale = Vec::new();
        // Copies of a record describe the same app.
        let mut seen = HashSet::new();
        let elsewhere = found.app_data.iter().chain(&found.scanned);
        let rows = found.near.iter().map(|row| (true, row));
        for (near, row) in rows.chain(elsewhere.map(|row| (false, row))) {
            let record = &row.instance;
            let port = record.ws_port;
            // One that is only busy counts like any other, or a slow moment
            // would lead to another app.
            let silent = (row.state() == "unresponsive").then(|| recorded_identity(record));
            let Some(identity) = row.identity.as_ref().or(silent.as_ref()) else {
                if row.unauthorized && near {
                    unauthorized_ports.push(port);
                } else if row.unauthorized {
                    unauthorized_elsewhere.push(port);
                } else if row.legacy_plugin {
                    legacy_ports.push(port);
                } else if near {
                    stale.push(StaleRecord {
                        instance: record.clone(),
                        reason: row.error.clone().unwrap_or_default(),
                    });
                }
                continue;
            };
            let (app_id, instance_id) = (self.app_id.as_deref(), self.instance_id.as_deref());
            if validate_identity(identity, app_id, instance_id, None).is_err() || !seen.insert(port)
            {
                continue;
            }
            let scanned = record.pid_file.as_os_str().is_empty();
            let app = ResolvedConnection {
                host: self.host.clone(),
                port,
                source: if scanned {
                    ConnectionSource::PortScan
                } else {
                    ConnectionSource::PidFile
                },
                instance: (!scanned).then(|| record.clone()),
                identity: Some(identity.clone()),
            };
            let facts = ProjectFacts::of(Some(identity), Some(record));
            if self.project.as_deref().is_none_or(|p| facts.matches(p)) {
                candidates.push((self.tie(identity, record, near), app));
            } else {
                other_projects.push(app);
            }
        }

        // The closest tie decides, also between apps that match a constraint.
        // Equally close apps are ambiguous.
        let closest = candidates.iter().map(|(tie, _)| *tie).max();
        let mut apps: Vec<_> = candidates
            .into_iter()
            .filter(|(tie, _)| Some(*tie) == closest)
            .map(|(_, app)| app)
            .collect();
        if closest.unwrap_or(Tie::None) <= Tie::Checkout && !self.constrained() {
            // A dead or replaced app named by a near record must not silently
            // hand the session to whatever other app runs.
            if unauthorized_ports.is_empty() && legacy_ports.is_empty() {
                if let Some(same_app) = stale_record_gate(&stale, &apps, self.any_app)? {
                    apps = same_app;
                }
            }
            // Exactly one verified app is left and nothing ties the working
            // directory to another: select it, unless it reports a different
            // project. Several apps share the default ports.
            if self.local && !self.any_app {
                if let [only] = apps.as_slice() {
                    project_gate(&self.cwd, only)?;
                }
            }
        }
        if !apps.is_empty() {
            let app = select_unique(apps)?;
            let mut recorded = found.near.iter().chain(&found.app_data);
            let silent = recorded
                .find(|row| row.instance.ws_port == app.port && row.state() == "unresponsive");
            return match silent {
                Some(row) => Err(format!(
                    "connection_failed: {} pid {} on port {}: {}",
                    describe_record(&row.instance),
                    row.instance.pid,
                    app.port,
                    row.error.as_deref().unwrap_or_default()
                )),
                None => Ok(app),
            };
        }
        if !unauthorized_ports.is_empty() {
            return Err(format!(
                "unauthorized: running app on port(s) {unauthorized_ports:?} refused identity; {UNAUTHORIZED_HINT}"
            ));
        }
        if !legacy_ports.is_empty() {
            return Err(legacy_plugin_error(&legacy_ports));
        }
        if !other_projects.is_empty() {
            let selector = self.project.as_deref().unwrap_or_default();
            let running = other_projects
                .iter()
                .map(|app| {
                    let facts = ProjectFacts::of(app.identity.as_ref(), app.instance.as_ref());
                    format!("{} on port {}", describe_project(&facts), app.port)
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "project_mismatch: no running app belongs to project '{selector}'; running: {running}. Run `tauri-connector status` to list projects"
            ));
        }
        if !unauthorized_elsewhere.is_empty() {
            unauthorized_elsewhere.sort_unstable();
            return Err(format!(
                "unauthorized: no app answered without credentials, and the app(s) on port(s) {unauthorized_elsewhere:?} refused identity; {UNAUTHORIZED_HINT}"
            ));
        }
        Err(self.not_found())
    }

    /// The choice, if the records alone settle it and a port scan could not
    /// change it.
    fn settled(&self, found: &Found) -> Option<Result<ResolvedConnection, String>> {
        let choice = self.choose(found);
        if self.pid_file.is_some() {
            return Some(choice);
        }
        // Up to 0.17.12 a second instance replaced the record of the first,
        // which then only a scan finds.
        let every_instance_has_a_record = |app: &AppIdentity| app.log_dir.is_some();
        let own_project = |app: &AppIdentity| {
            let roots = self.cwd_root.as_deref().zip(app.project_root.as_deref());
            roots.is_some_and(|(cwd_root, root)| same_dir(cwd_root, root))
        };
        let settled = choice.as_ref().is_ok_and(|app| {
            self.instance_id.is_some()
                || app
                    .identity
                    .as_ref()
                    .is_some_and(|app| every_instance_has_a_record(app) && own_project(app))
        });
        settled.then_some(choice)
    }

    /// `app_not_found` naming every place discovery looked.
    fn not_found(&self) -> String {
        let range = crate::ports::ws_scan_range();
        let (start, end) = (range.start(), range.end());
        let matching = if self.constrained() { "matching " } else { "" };
        if !self.local {
            return format!(
                "app_not_found: no {matching}running connector app answered on {} ports {start}-{end}. Start the app there with the connector enabled and a bind address this machine can reach, or pass --port when it uses a port outside that range",
                self.host
            );
        }
        let app_data = app_data_root()
            .map(|root| {
                format!(
                    "{}/<identifier>/.tauri-connector/.connector.json",
                    root.display()
                )
            })
            .unwrap_or_else(|| "the app data directory".to_string());
        format!(
            "app_not_found: no {matching}running connector app found. Checked `.connector.json` under target/ directories at and above {}, live records in {app_data} (apps outside target/, e.g. a bundle launched with `open`), and ports {start}-{end}. Start the app with the connector enabled (debug build, connector feature), or pass --pid-file or --port when it uses a port outside that range",
            self.cwd.display(),
        )
    }
}

/// Whether `host` is this machine.
pub(crate) fn is_local(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Find the app the caller means. An exact port is used as is. Otherwise the
/// records say where to look and, unless that settles it, so does a port
/// scan; only what a port answers counts. Explicit constraints never fall
/// back.
pub async fn resolve_connection(opts: ConnectionOptions) -> Result<ResolvedConnection, String> {
    let request = Request::new(opts);
    if let Some(port) = request.exact_port()? {
        return request.endpoint(port).await;
    }
    let mut found = request.ask_records().await;
    if let Some(choice) = request.settled(&found) {
        return choice;
    }
    request.scan(&mut found).await;
    request.choose(&found)
}

/// Everything discovery finds, for `status`.
#[derive(Debug, Clone)]
pub struct Survey {
    pub host: String,
    /// The app every other command would use, or why there is none.
    pub resolved: Result<ResolvedConnection, String>,
    /// Every instance: those with a record, newest first, then the others by
    /// port.
    pub instances: Vec<InstanceStatus>,
}

/// [`resolve_connection`], and a row for every instance found on the way.
/// Always scans the ports, so that it lists every app.
pub async fn survey(opts: ConnectionOptions) -> Survey {
    let request = Request::new(opts);
    let mut found = request.ask_records().await;
    let settled = request.settled(&found);
    if request.pid_file.is_none() {
        request.scan(&mut found).await;
    }
    let resolved = match request.exact_port() {
        Ok(Some(port)) => request.endpoint(port).await,
        Ok(None) => settled.unwrap_or_else(|| request.choose(&found)),
        Err(error) => Err(error),
    };
    let mut instances = found.into_rows();
    // An exact port can lie outside the scan range.
    let elsewhere = resolved
        .as_ref()
        .ok()
        .and_then(|app| port_scan_status(app, &instances));
    instances.extend(elsewhere);
    Survey {
        host: request.host,
        resolved,
        instances,
    }
}

/// Kept for the released 0.17 CLI and MCP server; remove with 0.18.
#[doc(hidden)]
pub async fn endpoint_identity(
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> Result<AppIdentity, String> {
    Ok(identify_port(host, port, timeout_ms).await?)
}

/// The rows of [`survey`] that records lead to. Kept for the released 0.17
/// CLI; remove with 0.18.
#[doc(hidden)]
pub async fn instance_statuses(
    cwd: &Path,
    app_id: Option<&str>,
    pid_file: Option<&Path>,
    host: Option<&str>,
) -> Vec<InstanceStatus> {
    let request = Request::new(ConnectionOptions {
        cwd: cwd.to_path_buf(),
        host: host.map(str::to_owned),
        app_id: app_id.map(str::to_owned),
        pid_file: pid_file.map(Path::to_path_buf),
        ..ConnectionOptions::from_current_dir()
    });
    request.ask_records().await.into_rows()
}

/// The rows of [`survey`] that a port scan adds to `statuses`. Kept for the
/// released 0.17 CLI; remove with 0.18.
#[doc(hidden)]
pub async fn scan_statuses(host: &str, statuses: &[InstanceStatus]) -> Vec<InstanceStatus> {
    let request = Request::new(ConnectionOptions {
        host: Some(host.to_owned()),
        ..ConnectionOptions::from_current_dir()
    });
    // Another app can have the port of a stale record.
    let listed = statuses.iter().filter(|row| !row.stale);
    let mut found = Found {
        asked: listed.map(|row| row.instance.ws_port).collect(),
        ..Found::default()
    };
    request.scan(&mut found).await;
    found.scanned
}

/// Exported by the 0.17 releases; remove with 0.18.
#[doc(hidden)]
pub fn is_unauthorized_error(error: &str) -> bool {
    ConnectorError::parse(error).code() == "unauthorized"
}

/// `R2 (com.example.r2) [project R2 at /src/r2]`, or `unknown project`.
fn describe_project(facts: &ProjectFacts<'_>) -> String {
    let app = match (facts.app_name, facts.app_id) {
        (Some(name), Some(id)) => format!("{name} ({id})"),
        (None, Some(id)) => id.to_string(),
        (Some(name), None) => name.to_string(),
        (None, None) => "an app".to_string(),
    };
    match facts.root {
        Some(root) => format!("{app} [project {} at {}]", facts.label(), root.display()),
        None => format!("{app} [{}]", facts.label()),
    }
}

/// Refuse a fallback app that belongs to a different project than `cwd`, or to
/// another checkout of the same repository.
/// Apps that do not report a project root (plugins before 0.17.5) pass.
pub fn project_gate(cwd: &Path, candidate: &ResolvedConnection) -> Result<(), String> {
    let facts = ProjectFacts::of(candidate.identity.as_ref(), candidate.instance.as_ref());
    let project = cwd_project_root(cwd).filter(|here| is_other_project(Some(here), facts.root));
    let in_other = |here: &PathBuf| facts.root.is_some_and(|root| is_other_checkout(here, root));
    let here = match (project, checkout_of(cwd).filter(in_other)) {
        (Some(project), _) => format!("the project at {}", project.display()),
        (None, Some(here)) => format!("another checkout of its repository, {}", here.display()),
        (None, None) => return Ok(()),
    };
    let selector = facts.name.or(facts.app_id).unwrap_or_default();
    Err(format!(
        "project_mismatch: the only running app is {} on port {}, but this directory belongs to {here}. Start this project's app, or pass --project '{selector}' (or --port {}) to use the other one, or set {ANY_APP_ENV}=1 (CLI: --any-app)",
        describe_project(&facts),
        candidate.port,
        candidate.port,
    ))
}

/// The folder of the git checkout that `dir` is in.
fn checkout_of(dir: &Path) -> Option<PathBuf> {
    let nearest = checkouts(dir).into_iter().next();
    nearest.map(|(root, _)| root)
}

pub fn select_unique(
    mut candidates: Vec<ResolvedConnection>,
) -> Result<ResolvedConnection, String> {
    match candidates.len() {
        0=>Err("app_not_found: no endpoint satisfies the requested identity; no default-instance fallback was attempted".into()),
        1=>Ok(candidates.remove(0)),
        _=>{
            let summaries=candidates.iter().map(|candidate|json!({"host":candidate.host,"port":candidate.port,"appId":candidate.identity.as_ref().map(|identity|&identity.app_id),"appInstanceId":candidate.identity.as_ref().map(|identity|&identity.app_instance_id),"project":ProjectFacts::of(candidate.identity.as_ref(),candidate.instance.as_ref()).label()})).collect::<Vec<_>>();
            Err(format!("ambiguous_app: {} verified candidates {}; specify --project, --app-instance-id or --host/--port",candidates.len(),json!(summaries)))
        },
    }
}

pub fn validate_identity(
    identity: &AppIdentity,
    app_id: Option<&str>,
    instance_id: Option<&str>,
    hint: Option<&ConnectorInstance>,
) -> Result<(), String> {
    if app_id.is_some_and(|id| identity.app_id != id)
        || instance_id.is_some_and(|id| identity.app_instance_id != id)
    {
        return Err("app_identity_mismatch: endpoint does not match requested app".into());
    }
    if let Some(hint) = hint {
        if hint.pid != identity.pid
            || hint
                .started_at
                .is_some_and(|start| start != identity.started_at)
            || hint
                .app_id
                .as_deref()
                .is_some_and(|id| id != identity.app_id)
            || hint
                .app_instance_id
                .as_deref()
                .is_some_and(|id| id != identity.app_instance_id)
        {
            return Err("app_identity_mismatch: stale PID file or reused endpoint/process".into());
        }
    }
    Ok(())
}

/// Read all matching records near `cwd`.
pub fn discover_instances(
    cwd: &Path,
    app_id: Option<&str>,
    pid_file: Option<&Path>,
) -> Vec<ConnectorInstance> {
    let named = pid_file
        .map(Path::to_path_buf)
        .or_else(|| env_path(PID_FILE_ENV));
    let paths = match named {
        Some(path) => vec![path],
        None => pid_file_candidates(cwd)
            .iter()
            .filter_map(|path| path.parent())
            .flat_map(record_files)
            .collect(),
    };

    let mut seen = HashSet::new();
    let mut instances = Vec::new();
    for path in paths {
        let key = path.canonicalize().unwrap_or(path.clone());
        if !seen.insert(key) {
            continue;
        }
        let Some(instance) = read_instance_file(&path) else {
            continue;
        };
        if app_id.is_some_and(|id| instance.app_id.as_deref() != Some(id)) {
            continue;
        }
        instances.push(instance);
    }
    instances
}

/// Overrides the per-user app data root searched for PID files of apps that
/// run outside a `target/` directory (tests, unusual layouts).
pub const APP_DATA_ROOT_ENV: &str = "TAURI_CONNECTOR_APP_DATA_ROOT";

/// Where Tauri keeps `app_data_dir()` for every app: `~/Library/Application
/// Support` (macOS), `%APPDATA%` (Windows), `$XDG_DATA_HOME` or
/// `~/.local/share` (Linux).
pub fn app_data_root() -> Option<PathBuf> {
    if let Some(root) = env_path(APP_DATA_ROOT_ENV) {
        return Some(root);
    }
    #[cfg(target_os = "macos")]
    {
        env_path("HOME").map(|home| home.join("Library/Application Support"))
    }
    #[cfg(windows)]
    {
        env_path("APPDATA")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        env_path("XDG_DATA_HOME").or_else(|| env_path("HOME").map(|home| home.join(".local/share")))
    }
}

/// The records in `dir`: `.connector.json`, and `.connector-<pid>.json` for
/// each instance that started while another running one had that name.
pub fn record_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name == RECORD_FILE || (name.starts_with(".connector-") && name.ends_with(".json"))
            })
        })
        .map(|entry| entry.path())
        .collect();
    files.sort_by_key(|path| (!path.ends_with(RECORD_FILE), path.clone()));
    files
}

/// PID files that apps outside a `target/` directory (a packaged `.app`
/// launched with `open`, an installed build) write to
/// `<root>/<identifier>/.tauri-connector/`.
pub fn app_data_pid_files(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(".tauri-connector"))
        .collect();
    dirs.sort();
    dirs.iter().flat_map(|dir| record_files(dir)).collect()
}

/// Records of running apps from [`app_data_pid_files`]. Records of exited
/// apps are skipped: an app closed long ago is not a stale-record error for
/// whatever directory the CLI runs in.
pub fn app_data_instances(app_id: Option<&str>) -> Vec<ConnectorInstance> {
    app_data_root()
        .map(|root| app_data_pid_files(&root))
        .unwrap_or_default()
        .iter()
        .filter_map(|path| read_instance_file(path))
        .filter(|instance| app_id.is_none_or(|id| instance.app_id.as_deref() == Some(id)))
        .filter(|instance| pid_is_alive(instance.pid))
        .collect()
}

/// Build the candidate list documented by the CLI/playbook.
pub fn pid_file_candidates(cwd: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for root in cwd.ancestors().take(8) {
        candidates.extend([
            root.join("src-tauri/target/.connector.json"),
            root.join("src-tauri/target/debug/.connector.json"),
            root.join("src-tauri/target/release/.connector.json"),
            root.join("target/.connector.json"),
            root.join("target/debug/.connector.json"),
            root.join("target/release/.connector.json"),
        ]);
    }
    candidates
}

fn read_instance_file(path: &Path) -> Option<ConnectorInstance> {
    #[derive(Deserialize)]
    struct RawInstance {
        pid: u32,
        ws_port: u16,
        #[serde(default)]
        mcp_port: Option<u16>,
        #[serde(default)]
        mcp_port_source: Option<String>,
        #[serde(default)]
        bridge_port: Option<u16>,
        #[serde(default)]
        app_name: Option<String>,
        #[serde(default)]
        app_id: Option<String>,
        #[serde(default, alias = "appInstanceId")]
        app_instance_id: Option<String>,
        #[serde(default)]
        log_dir: Option<PathBuf>,
        #[serde(default)]
        exe: Option<PathBuf>,
        #[serde(default)]
        started_at: Option<u64>,
        #[serde(default)]
        project_name: Option<String>,
        #[serde(default)]
        project_root: Option<PathBuf>,
        #[serde(default)]
        cargo_package: Option<String>,
        #[serde(default)]
        startup_error: Option<String>,
    }

    let raw: RawInstance = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some(ConnectorInstance {
        pid: raw.pid,
        ws_port: raw.ws_port,
        mcp_port: raw.mcp_port,
        mcp_port_source: raw.mcp_port_source,
        bridge_port: raw.bridge_port,
        app_name: raw.app_name,
        app_id: raw.app_id,
        app_instance_id: raw.app_instance_id,
        log_dir: raw.log_dir,
        exe: raw.exe,
        started_at: raw.started_at,
        pid_file: path.to_path_buf(),
        project_name: raw.project_name,
        project_root: raw.project_root,
        cargo_package: raw.cargo_package,
        startup_error: raw.startup_error,
    })
}

/// Ping a connector WebSocket endpoint.
pub async fn ping_ws(host: &str, port: u16, timeout_ms: u64) -> Result<(), String> {
    let limit = Duration::from_millis(timeout_ms);
    let deadline = Instant::now() + limit;
    let mut ws = crate::open_socket(host, port, limit).await?;

    let payload = json!({ "id": "discovery-ping", "type": "ping" }).to_string();
    ws.send(Message::Text(payload.into()))
        .await
        .map_err(|e| format!("ping send failed: {e}"))?;

    let next = tokio::time::timeout_at(deadline, ws.next())
        .await
        .map_err(|_| "ping timed out".to_string())?;
    let Some(Ok(Message::Text(text))) = next else {
        return Err("ping returned no text response".to_string());
    };
    let value: serde_json::Value =
        serde_json::from_str(text.as_ref()).map_err(|e| format!("invalid ping JSON: {e}"))?;
    if value.get("result").and_then(|v| v.as_str()) == Some("pong") {
        Ok(())
    } else {
        Err("ping did not return pong".to_string())
    }
}

/// Whether a process with this id runs.
#[cfg(unix)]
pub fn pid_is_alive(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // Zero and negative ids name process groups.
    let Some(pid) = i32::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    // SAFETY: signal 0 only asks whether the process exists.
    let found = unsafe { kill(pid, 0) } == 0;
    // Another user's process refuses the signal, but it runs.
    found || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

/// Whether a process with this id runs.
#[cfg(windows)]
pub fn pid_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    // SAFETY: the handle is checked before use and closed exactly once.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            // A process this user may not open runs all the same.
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        // An exited process can be opened while anything holds a handle to it.
        let running = WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
        CloseHandle(process);
        running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(port: u16) -> ConnectorInstance {
        ConnectorInstance {
            pid: 42,
            ws_port: port,
            mcp_port: None,
            mcp_port_source: None,
            bridge_port: None,
            app_name: None,
            app_id: Some("com.example.app".into()),
            app_instance_id: None,
            log_dir: None,
            exe: None,
            started_at: None,
            pid_file: PathBuf::from("/tmp/.connector.json"),
            project_name: None,
            project_root: None,
            cargo_package: None,
            startup_error: None,
        }
    }

    #[test]
    fn a_port_scanned_connection_is_listed_as_an_instance() {
        let identity = AppIdentity {
            app_instance_id: "inst-1".into(),
            app_id: "com.example.strata".into(),
            pid: 4242,
            started_at: 7,
            log_dir: Some("/tmp/strata".into()),
            ..AppIdentity::default()
        };
        let resolved = ResolvedConnection {
            host: "127.0.0.1".into(),
            port: 9561,
            source: ConnectionSource::PortScan,
            instance: None,
            identity: Some(identity),
        };
        let row = port_scan_status(&resolved, &[]).expect("listed");
        assert_eq!(row.state(), "ready");
        assert_eq!(row.instance.ws_port, 9561);
        assert_eq!(row.instance.pid, 4242);
        assert_eq!(row.instance.app_id.as_deref(), Some("com.example.strata"));
        assert_eq!(
            row.instance.log_dir.as_deref(),
            Some(Path::new("/tmp/strata"))
        );
        assert!(row.instance.pid_file.as_os_str().is_empty());
        // Not duplicated when another row already names the port.
        assert!(port_scan_status(&resolved, &[row]).is_none());
        // The record of an app that is gone does not hide it.
        let stale = record_status(record(9561), false, None);
        assert!(port_scan_status(&resolved, &[stale]).is_some());
    }

    #[test]
    fn candidates_include_documented_locations() {
        let cwd = Path::new("/tmp/example/app");
        let candidates = pid_file_candidates(cwd);
        assert!(candidates
            .iter()
            .any(|p| p.ends_with("src-tauri/target/.connector.json")));
        assert!(candidates
            .iter()
            .any(|p| p.ends_with("target/debug/.connector.json")));
    }

    #[test]
    fn every_instance_sharing_a_target_directory_is_found() {
        let root = std::env::temp_dir().join(format!("tc-records-{}", uuid::Uuid::new_v4()));
        let target = root.join("target");
        std::fs::create_dir_all(&target).unwrap();
        for (name, pid) in [
            (".connector-12.json", 12),
            (".connector.json", 11),
            // Being written, or not a record.
            (".connector-13.json.tmp", 13),
            (".connector.json.tmp", 14),
            ("connector-15.json", 15),
        ] {
            std::fs::write(
                target.join(name),
                json!({"pid":pid,"ws_port":1}).to_string(),
            )
            .unwrap();
        }
        let pids: Vec<u32> = discover_instances(&root, None, None)
            .iter()
            .map(|instance| instance.pid)
            .collect();
        assert_eq!(pids, [11, 12]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn instance_snapshot_dir_prefers_log_dir() {
        let instance = ConnectorInstance {
            log_dir: Some(PathBuf::from("/tmp/logs")),
            ..record(9555)
        };
        assert_eq!(
            instance.snapshots_dir(),
            PathBuf::from("/tmp/logs/snapshots")
        );
    }

    #[test]
    fn a_record_is_judged_by_what_its_port_answers() {
        let app = |app_id: &str| AppIdentity {
            app_instance_id: "one".into(),
            app_id: app_id.into(),
            pid: 42,
            ..AppIdentity::default()
        };
        let row = |answer| record_status(record(9555), true, Some(&answer));
        let refused = |text: &str| row(Err(ConnectorError::parse(text)));

        let ready = row(Ok(app("com.example.app")));
        assert_eq!((ready.state(), ready.error), ("ready", None));
        let replaced = row(Ok(app("com.example.other")));
        assert_eq!(replaced.state(), "stale");
        assert_eq!(
            replaced.error.as_deref(),
            Some("port 9555 now answers as com.example.other pid 42")
        );
        // An app that wants a token, or is too old to say who it is, runs.
        let locked = refused(
            r#"{"code":"unauthorized","message":"Workflow credential is missing or invalid"}"#,
        );
        assert_eq!(
            (locked.state(), locked.ws_reachable),
            ("unauthorized", true)
        );
        let old = refused(&legacy_plugin_error(&[9555]));
        assert_eq!((old.state(), old.ws_reachable), ("legacy_plugin", true));
        let silent = row(Err(ConnectorError::silence("connection_failed: x")));
        assert_eq!(
            (silent.state(), silent.ws_reachable),
            ("unresponsive", false)
        );
        assert!(!silent.stale);
        let closed = refused("connection_failed: Connection refused");
        assert_eq!((closed.state(), closed.ws_reachable), ("stale", false));

        let older: InstanceStatus = serde_json::from_value(json!({
            "instance": serde_json::to_value(&closed.instance).unwrap(),
            "pid_alive": true, "ws_reachable": false, "stale": true, "error": null
        }))
        .unwrap();
        assert_eq!(older.state(), "stale");
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn a_reused_pid_does_not_keep_an_unreachable_instance_in_status() {
        let mut instance = record(19555);
        instance.pid = std::process::id();
        instance.exe = Some(std::env::current_exe().unwrap());
        let mut row = record_status(instance, true, None);
        assert!(row.still_running("127.0.0.1"));
        row.instance.exe = Some("/tmp/old-fixture".into());
        assert!(!row.still_running("127.0.0.1"));
        assert!(row.still_running("remote"));
    }

    #[test]
    fn only_a_running_process_is_alive() {
        assert!(pid_is_alive(std::process::id()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert!(!pid_is_alive(child.id()));
        assert!(!pid_is_alive(0));
        assert!(!pid_is_alive(u32::MAX));
        // Not this user's process, outside a container.
        #[cfg(unix)]
        assert!(pid_is_alive(1));
    }

    #[test]
    fn records_and_process_ids_only_describe_this_machine() {
        for host in ["127.0.0.1", "localhost", "[::1]", "0.0.0.0"] {
            assert!(is_local(host), "{host}");
        }
        for host in ["192.168.1.20", "devbox", "host.docker.internal"] {
            assert!(!is_local(host), "{host}");
        }
    }
}

#[cfg(test)]
mod choice_tests {
    use super::*;
    use crate::identity::create_worktree;

    /// Two projects in one folder below the home directory, and a project
    /// nested in the first.
    struct Dirs {
        base: PathBuf,
        home: PathBuf,
        work: PathBuf,
        r2: PathBuf,
        inspector: PathBuf,
        shop: PathBuf,
    }

    impl Dirs {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!("tc-choice-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&base).unwrap();
            let base = base.canonicalize().unwrap();
            let home = base.join("home");
            let work = home.join("work");
            let r2 = work.join("r2");
            let inspector = r2.join("tools/inspector");
            let shop = work.join("shop");
            for project in [&r2, &inspector, &shop] {
                crate::project::create_project(project);
            }
            Self {
                base,
                home,
                work,
                r2,
                inspector,
                shop,
            }
        }

        fn from(&self, cwd: &Path) -> Request {
            let options = ConnectionOptions {
                cwd: cwd.to_path_buf(),
                ..ConnectionOptions::from_current_dir()
            };
            Request {
                home: Some(self.home.clone()),
                ..Request::new(options)
            }
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// An app that started in `workspace`. Its port doubles as its pid.
    fn app(port: u16, workspace: &Path, root: Option<&Path>) -> AppIdentity {
        AppIdentity {
            app_instance_id: format!("instance-{port}"),
            app_id: format!("com.example.app{port}"),
            pid: port.into(),
            workspace_path: Some(workspace.to_path_buf()),
            project_root: root.map(Path::to_path_buf),
            ..AppIdentity::default()
        }
    }

    fn scanned(apps: &[AppIdentity]) -> Found {
        Found {
            scanned: apps
                .iter()
                .map(|app| scanned_status(app.pid as u16, app))
                .collect(),
            ..Found::default()
        }
    }

    /// The row of a record near the working directory.
    fn near(app: &AppIdentity, alive: bool) -> InstanceStatus {
        let record = ConnectorInstance {
            pid_file: format!("target/.connector-{}.json", app.pid).into(),
            ..scanned_status(app.pid as u16, app).instance
        };
        record_status(record, alive, Some(&Ok(app.clone())))
    }

    #[test]
    fn the_root_and_the_home_directory_contain_every_project_and_tie_none() {
        let dirs = Dirs::new();
        let here = dirs.from(&dirs.r2.join("src-tauri"));
        let tie = |workspace: &Path, root: Option<&Path>| {
            let app = app(1, workspace, root);
            here.tie(&app, &scanned_status(1, &app).instance, false)
        };
        for everywhere in [Path::new("/"), &dirs.base, &dirs.home] {
            assert_eq!(tie(everywhere, None), Tie::None);
            assert_eq!(tie(everywhere, Some(everywhere)), Tie::None);
        }
        // A real parent folder ties, but the project an app reports counts
        // first: its neighbours can be started from the same folder.
        assert!(matches!(tie(&dirs.work, None), Tie::Workspace(_)));
        assert!(matches!(
            tie(Path::new("/"), Some(&dirs.r2)),
            Tie::Project(_)
        ));
        assert_eq!(tie(&dirs.work, Some(&dirs.shop)), Tie::None);
        assert!(tie(&dirs.r2, Some(&dirs.r2)) > tie(&dirs.r2, None));
    }

    #[test]
    fn the_innermost_project_is_chosen_and_equals_are_ambiguous() {
        let dirs = Dirs::new();
        let mut apps = vec![
            app(1, &dirs.r2, Some(&dirs.r2)),
            app(2, &dirs.inspector, Some(&dirs.inspector)),
            app(3, &dirs.shop, Some(&dirs.shop)),
        ];
        let port = |cwd: &Path, apps: &[AppIdentity]| {
            dirs.from(cwd).choose(&scanned(apps)).map(|app| app.port)
        };
        assert_eq!(port(&dirs.r2, &apps), Ok(1));
        assert_eq!(port(&dirs.inspector.join("src-tauri"), &apps), Ok(2));
        assert_eq!(port(&dirs.shop, &apps), Ok(3));
        let error = port(&dirs.work, &apps).unwrap_err();
        assert!(error.starts_with("ambiguous_app: 3"), "{error}");

        // A second instance, which only its id or port can tell apart.
        apps.push(app(4, &dirs.r2, Some(&dirs.r2)));
        let error = port(&dirs.r2, &apps).unwrap_err();
        assert!(error.starts_with("ambiguous_app: 2"), "{error}");
        let second = Request {
            instance_id: Some("instance-4".into()),
            ..dirs.from(&dirs.r2)
        };
        assert_eq!(second.choose(&scanned(&apps)).unwrap().port, 4);
    }

    #[test]
    fn an_app_opened_from_finder_never_stands_in_for_the_projects_own() {
        let dirs = Dirs::new();
        let here = dirs.from(&dirs.r2);
        let own = app(1, &dirs.r2.join("src-tauri"), None);
        let finder = app(2, Path::new("/"), None);
        let mut found = scanned(std::slice::from_ref(&finder));
        found.near.push(near(&own, true));
        assert_eq!(here.choose(&found).unwrap().port, 1);
        found.near = vec![near(&own, false)];
        let error = here.choose(&found).unwrap_err();
        assert!(error.starts_with("stale_pid_file"), "{error}");
        assert!(error.contains("process 1 is not running"), "{error}");
        // Nothing says that this directory's app is another one.
        found.near.clear();
        assert_eq!(here.choose(&found).unwrap().port, 2);
    }

    #[test]
    fn apps_sharing_a_target_directory_are_told_apart_by_project() {
        let dirs = Dirs::new();
        let shop = app(3, &dirs.shop, Some(&dirs.shop));
        let mut found = Found {
            near: vec![near(&shop, true)],
            ..Found::default()
        };
        assert_eq!(dirs.from(&dirs.shop).choose(&found).unwrap().port, 3);
        assert_eq!(dirs.from(&dirs.work).choose(&found).unwrap().port, 3);
        let error = dirs.from(&dirs.r2).choose(&found).unwrap_err();
        assert!(error.starts_with("project_mismatch"), "{error}");
        found
            .near
            .push(near(&app(1, &dirs.r2, Some(&dirs.r2)), false));
        let error = dirs.from(&dirs.r2).choose(&found).unwrap_err();
        assert!(error.starts_with("stale_pid_file"), "{error}");
    }

    #[test]
    fn a_project_inside_another_is_never_served_by_the_other_app() {
        // A worktree below the main checkout: the same app twice.
        let dirs = Dirs::new();
        let checkout = |port: u16, root: &Path| AppIdentity {
            app_id: "com.example.r2".into(),
            ..app(port, root, Some(root))
        };
        let outer = checkout(1, &dirs.r2);
        let inner = checkout(2, &dirs.inspector);
        let both = [outer.clone(), inner.clone()];
        for (cwd, own, other) in [
            (&dirs.inspector, &inner, &outer),
            (&dirs.r2, &outer, &inner),
        ] {
            let here = dirs.from(cwd);
            assert_eq!(here.choose(&scanned(&both)).unwrap().port, own.pid as u16);
            let mut found = scanned(std::slice::from_ref(other));
            let error = here.choose(&found).unwrap_err();
            assert!(error.starts_with("project_mismatch"), "{error}");
            // Its own app has crashed.
            found.near.push(near(own, false));
            let error = here.choose(&found).unwrap_err();
            assert!(error.starts_with("stale_pid_file"), "{error}");
            let root = other.project_root.as_ref().unwrap().display();
            assert!(error.contains(&format!("from {root} pid")), "{error}");
        }
    }

    #[test]
    fn an_app_in_another_checkout_is_used_only_on_request() {
        let dirs = Dirs::new();
        let main = dirs.home.join("mono");
        for worktree in [main.join(".worktrees/x"), dirs.home.join("x")] {
            create_worktree(&main.join(".git"), &worktree);
            for (here, there) in [(&worktree, &main), (&main, &worktree)] {
                // Started straight from `target/`, an app reports the Cargo
                // workspace.
                for (own, other) in [("apps/a", "apps/a"), ("apps/a", ""), ("", "apps/a")] {
                    let (own, other) = (here.join(own), there.join(other));
                    for dir in [&own, &other] {
                        std::fs::create_dir_all(dir).unwrap();
                    }
                    let theirs = app(2, &other, Some(&other));
                    let mut found = scanned(std::slice::from_ref(&theirs));
                    for records in [vec![], vec![near(&theirs, true)]] {
                        found.near = records;
                        let error = dirs.from(here).choose(&found).unwrap_err();
                        assert!(error.starts_with("project_mismatch"), "{error}");
                        for part in [&other, here].map(|dir| dir.display().to_string()) {
                            assert!(error.contains(&part), "{error}");
                        }
                        for flag in ["--project 'com.example.app2'", "--port 2", "--any-app"] {
                            assert!(error.contains(flag), "{error}");
                        }
                        let asked = Request {
                            app_id: Some(theirs.app_id.clone()),
                            ..dirs.from(here)
                        };
                        let any = Request {
                            any_app: true,
                            ..dirs.from(here)
                        };
                        for request in [asked, any] {
                            assert_eq!(request.choose(&found).unwrap().port, 2);
                        }
                    }
                    // If both run, no record needs to say which is meant.
                    let ours = app(1, &own, Some(&own));
                    found.scanned.extend(scanned(&[ours]).scanned);
                    assert_eq!(dirs.from(here).choose(&found).unwrap().port, 1);
                }
            }
        }

        // The main checkout has an app in its root, the worktree has none.
        let r2 = app(3, &dirs.r2, Some(&dirs.r2));
        let found = scanned(std::slice::from_ref(&r2));
        let worktree = dirs.r2.join(".worktrees/x");
        create_worktree(&dirs.r2.join(".git"), &worktree);
        let error = dirs.from(&worktree).choose(&found).unwrap_err();
        assert!(error.starts_with("project_mismatch"), "{error}");

        // Elsewhere nothing says that it is the wrong one.
        let notes = dirs.home.join("notes");
        for dir in [notes.clone(), notes.join(".git")] {
            std::fs::create_dir(dir).unwrap();
            assert_eq!(dirs.from(&notes).choose(&found).unwrap().port, 3);
        }
    }

    #[test]
    fn an_app_of_the_same_checkout_is_closer_than_an_unrelated_one() {
        let dirs = Dirs::new();
        let docs = dirs.work.join("docs");
        std::fs::create_dir(&docs).unwrap();
        let (r2, shop) = (
            app(1, &dirs.r2, Some(&dirs.r2)),
            app(3, &dirs.shop, Some(&dirs.shop)),
        );
        let unrelated = app(4, Path::new("/"), Some(&dirs.base));
        let port = |apps: &[&AppIdentity]| {
            let apps: Vec<_> = apps.iter().copied().cloned().collect();
            let choice = dirs.from(&docs).choose(&scanned(&apps));
            choice
                .map(|app| app.port)
                .map_err(|error| error[..16].to_owned())
        };
        let ambiguous = Err("ambiguous_app: 2".to_owned());
        assert_eq!(port(&[&r2, &unrelated]), ambiguous);
        // A repository of the home directory ties nothing.
        std::fs::create_dir(dirs.home.join(".git")).unwrap();
        assert_eq!(port(&[&r2, &unrelated]), ambiguous);
        std::fs::create_dir(dirs.work.join(".git")).unwrap();
        assert_eq!(port(&[&r2, &unrelated]), Ok(1));
        assert_eq!(port(&[&r2, &shop]), ambiguous);

        // One that a nearby record names is closer, and missed if it is gone.
        let mut found = scanned(&[shop]);
        found.near.push(near(&r2, true));
        assert_eq!(dirs.from(&docs).choose(&found).unwrap().port, 1);
        found.near = vec![near(&r2, false)];
        let error = dirs.from(&docs).choose(&found).unwrap_err();
        assert!(error.starts_with("stale_pid_file"), "{error}");
    }

    #[test]
    fn a_moved_app_is_found_despite_the_build_output_it_left_behind() {
        let dirs = Dirs::new();
        let packages = dirs.work.join("packages");
        std::fs::create_dir_all(dirs.work.join("src-tauri/target")).unwrap();
        std::fs::create_dir(&packages).unwrap();
        let moved = app(1, &dirs.r2, Some(&dirs.r2));
        let other = app(3, &dirs.shop, Some(&dirs.shop));
        // It was killed before it moved, so its record is still there.
        let killed = AppIdentity {
            app_id: moved.app_id.clone(),
            ..app(2, &dirs.work, Some(&dirs.work))
        };
        let mut found = scanned(std::slice::from_ref(&moved));
        for record in [None, Some(near(&killed, false))] {
            found.near.extend(record);
            for cwd in [&dirs.work, &packages, &dirs.r2] {
                let chosen = dirs.from(cwd).choose(&found);
                assert_eq!(chosen.map(|app| app.port), Ok(1), "{}", cwd.display());
            }
        }

        // The record leads to this app only, and from no other project.
        found.scanned = scanned(&[moved.clone(), other.clone()]).scanned;
        assert_eq!(dirs.from(&dirs.work).choose(&found).unwrap().port, 1);
        found.scanned = scanned(&[other]).scanned;
        let error = dirs.from(&dirs.work).choose(&found).unwrap_err();
        assert!(error.starts_with("stale_pid_file"), "{error}");
        found.scanned = scanned(&[moved]).scanned;
        let error = dirs.from(&dirs.shop).choose(&found).unwrap_err();
        assert!(error.starts_with("project_mismatch"), "{error}");

        // While the old place still holds an app, this one belongs to another
        // checkout.
        for manifest in ["Cargo.toml", "src-tauri/Cargo.toml"] {
            let manifest = dirs.work.join(manifest);
            std::fs::write(&manifest, "").unwrap();
            let error = dirs.from(&dirs.work).choose(&found).unwrap_err();
            assert!(error.starts_with("stale_pid_file"), "{error}");
            std::fs::remove_file(manifest).unwrap();
        }
    }

    #[test]
    fn a_busy_app_is_chosen_like_any_other_and_then_reported() {
        let dirs = Dirs::new();
        let (r2, shop) = (
            app(1, &dirs.r2, Some(&dirs.r2)),
            app(3, &dirs.shop, Some(&dirs.shop)),
        );
        // Both records are in a `target/` directory above the projects.
        let silence = Err(ConnectorError::silence("connection_failed: x"));
        let busy = record_status(near(&r2, true).instance, true, Some(&silence));
        let found = Found {
            near: vec![busy, near(&shop, true)],
            ..Found::default()
        };
        let choose = |cwd: &Path, project: Option<&str>| {
            let request = Request {
                project: project.map(str::to_owned),
                ..dirs.from(cwd)
            };
            request.choose(&found).map(|app| app.port)
        };
        let runs = "connection_failed: unnamed app (com.example.app1) pid 1";
        assert_eq!(choose(&dirs.shop, None), Ok(3));
        for (cwd, project, expected) in [
            (&dirs.r2, None, runs),
            (&dirs.work, Some("com.example.app1"), runs),
            // As when both answer.
            (&dirs.work, None, "ambiguous_app: 2"),
        ] {
            let error = choose(cwd, project).unwrap_err();
            assert!(error.starts_with(expected), "{error}");
        }
    }

    #[test]
    fn a_scan_is_skipped_only_when_it_could_not_change_the_choice() {
        let dirs = Dirs::new();
        let settled = |request: &Request, app: &AppIdentity| {
            let found = Found {
                near: vec![near(app, true)],
                ..Found::default()
            };
            request.settled(&found).is_some()
        };
        let own = AppIdentity {
            log_dir: Some("/logs".into()),
            ..app(1, &dirs.r2, Some(&dirs.r2))
        };
        assert!(settled(&dirs.from(&dirs.r2.join("src-tauri")), &own));
        // An older plugin may have replaced another instance's record.
        let older = AppIdentity {
            log_dir: None,
            ..own.clone()
        };
        assert!(!settled(&dirs.from(&dirs.r2), &older));
        // Another project's app may run without a record.
        assert!(!settled(&dirs.from(&dirs.inspector), &own));
        assert!(!settled(&dirs.from(&dirs.work), &own));
        let by_instance = Request {
            instance_id: Some(older.app_instance_id.clone()),
            ..dirs.from(&dirs.work)
        };
        assert!(settled(&by_instance, &older));
    }

    #[test]
    fn paths_of_another_machine_are_not_compared() {
        let dirs = Dirs::new();
        let options = ConnectionOptions {
            cwd: dirs.r2.clone(),
            host: Some("192.168.1.20".into()),
            ..ConnectionOptions::from_current_dir()
        };
        let remote = Request::new(options);
        let there = app(1, Path::new("/src/r2"), Some(Path::new("/src/r2")));
        let mut found = scanned(std::slice::from_ref(&there));
        assert_eq!(remote.choose(&found).unwrap().port, 1);
        let error = dirs.from(&dirs.r2).choose(&found).unwrap_err();
        assert!(error.starts_with("project_mismatch"), "{error}");
        // A folder that both machines share can hold its record.
        found = scanned(&[app(2, Path::new("/src/shop"), Some(Path::new("/src/shop")))]);
        found.near.push(near(&there, true));
        assert_eq!(remote.choose(&found).unwrap().port, 1);
    }
}

#[cfg(test)]
mod project_tests {
    use super::*;

    fn scanned(root: Option<PathBuf>, name: Option<&str>) -> ResolvedConnection {
        ResolvedConnection {
            host: "127.0.0.1".into(),
            port: 9555,
            source: ConnectionSource::PortScan,
            instance: None,
            identity: Some(AppIdentity {
                app_instance_id: "inst".into(),
                app_id: "com.example.shop".into(),
                pid: 7,
                started_at: 1,
                inspection_protocol_version: 1,
                plugin_version: Some("0.17.5".into()),
                app_name: Some("GFIT Workout".into()),
                project_name: name.map(str::to_owned),
                project_root: root,
                ..AppIdentity::default()
            }),
        }
    }

    #[test]
    fn the_only_running_app_is_refused_when_it_belongs_to_another_project() {
        let base = std::env::temp_dir().join(format!("tc-gate-{}", uuid::Uuid::new_v4()));
        let base = {
            std::fs::create_dir_all(&base).unwrap();
            base.canonicalize().unwrap()
        };
        let r2 = base.join("r2");
        let shop = base.join("shop");
        crate::project::create_project(&r2);
        crate::project::create_project(&shop);

        let other = scanned(Some(shop.clone()), Some("GFIT Workout"));
        let error = project_gate(&r2, &other).unwrap_err();
        assert!(error.starts_with("project_mismatch:"), "{error}");
        assert!(
            error.contains("GFIT Workout (com.example.shop) [project GFIT Workout at"),
            "{error}"
        );
        assert!(error.contains("--project 'GFIT Workout'"), "{error}");
        // Same project (from src-tauri too), an older plugin, and a working
        // directory outside any Tauri project all keep the fallback.
        assert!(project_gate(&shop.join("src-tauri"), &other).is_ok());
        assert!(project_gate(&r2, &scanned(None, None)).is_ok());
        assert!(project_gate(&base, &other).is_ok());

        let row = port_scan_status(&scanned(None, None), &[]).unwrap();
        assert_eq!(row.project, "unknown project");
        let row = port_scan_status(&other, &[]).unwrap();
        assert_eq!(row.project, "GFIT Workout");
        assert_eq!(row.instance.project_root.as_deref(), Some(shop.as_path()));
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["project"], "GFIT Workout");
        assert_eq!(json["identity"]["projectName"], "GFIT Workout");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn pid_files_carry_the_project_and_older_ones_still_parse() {
        let dir = std::env::temp_dir().join(format!("tc-pid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".connector.json");
        std::fs::write(
            &path,
            r#"{"pid":1,"ws_port":9555,"app_id":"com.r2","project_name":"R2","project_root":"/src/r2","cargo_package":"r2-app","mcp_port_source":"TAURI_CONNECTOR_MCP_PORT"}"#,
        )
        .unwrap();
        let instance = read_instance_file(&path).unwrap();
        assert_eq!(
            instance.mcp_port_source.as_deref(),
            Some(crate::ports::MCP_PORT_VAR)
        );
        assert_eq!(instance.project_name.as_deref(), Some("R2"));
        assert_eq!(instance.project_root.as_deref(), Some(Path::new("/src/r2")));
        assert_eq!(instance.cargo_package.as_deref(), Some("r2-app"));
        assert!(ProjectFacts::of(None, Some(&instance)).matches("r2-app"));
        std::fs::write(&path, r#"{"pid":1,"ws_port":9555}"#).unwrap();
        let old = read_instance_file(&path).unwrap();
        assert!(old.mcp_port_source.is_none());
        assert_eq!(
            ProjectFacts::of(None, Some(&old)).label(),
            "unknown project"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
