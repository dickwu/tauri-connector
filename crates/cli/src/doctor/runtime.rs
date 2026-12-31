//! The Runtime section: which running app every other command would use,
//! whether that is the app of this project, and whether its connector works.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use connector_client::discovery::{
    self, ConnectionSource, ConnectorInstance, InstanceStatus, ResolvedConnection, Survey,
};
use connector_client::identity::AppIdentity;
use connector_client::project::ProjectFacts;
use connector_client::{ConnectorClient, ConnectorError};

use super::mcp_config::Clients;
use super::mcp_probe::{probe_mcp_streamable, ServedApp};
use super::project::Project;
use super::{version_checks, Check, Section};
use crate::versions::{self, PluginSource};

/// The app that answered.
pub(super) struct App {
    host: String,
    port: u16,
    source: ConnectionSource,
    /// Missing if the app does not say who it is: its plugin is too old, or it
    /// wants a token.
    identity: Option<AppIdentity>,
    /// Its `.connector.json`, the only place that names its MCP port.
    record: Option<ConnectorInstance>,
    plugin_version: Option<String>,
}

impl App {
    /// The app that `survey` settled on.
    pub(super) fn of(survey: &Survey) -> Option<Self> {
        let app = survey.resolved.as_ref().ok()?;
        let identity = app.identity.clone();
        Some(Self {
            host: app.host.clone(),
            port: app.port,
            source: app.source.clone(),
            plugin_version: identity.as_ref().and_then(|app| app.plugin_version.clone()),
            identity,
            record: record_of(app, &survey.instances),
        })
    }

    pub(super) fn facts(&self) -> ProjectFacts<'_> {
        ProjectFacts::of(self.identity.as_ref(), self.record.as_ref())
    }

    /// Whether this is the app of `project`: see [`Project::owns`]. Any is if
    /// there is none.
    fn is_of(&self, project: Option<&Project>) -> Option<bool> {
        match project {
            Some(project) => project.owns(&self.facts(), self.record.as_ref()),
            None => Some(true),
        }
    }

    pub(super) fn mcp_port(&self) -> Option<u16> {
        self.record.as_ref()?.mcp_port
    }

    fn pid(&self) -> Option<u32> {
        let identity = self.identity.as_ref().map(|app| app.pid);
        identity.or_else(|| self.record.as_ref().map(|record| record.pid))
    }

    pub(super) fn json(&self) -> Value {
        let facts = self.facts();
        json!({
            "name": facts.app_name,
            "id": facts.app_id,
            "pid": self.pid(),
            "project": facts.name,
            "project_root": facts.root,
            "host": self.host,
            "port": self.port,
            "mcp_port": self.mcp_port(),
            "plugin_version": self.plugin_version,
        })
    }

    /// `R2 (com.example.r2), pid 42`.
    fn label(&self) -> String {
        let facts = self.facts();
        let mut label = match (facts.app_name, facts.app_id) {
            (Some(name), Some(id)) => format!("{name} ({id})"),
            (Some(name), None) | (None, Some(name)) => name.to_string(),
            (None, None) => format!("an unknown app on port {}", self.port),
        };
        if let Some(pid) = self.pid() {
            label.push_str(&format!(", pid {pid}"));
        }
        label
    }

    /// Which app the checks below are about.
    fn check(&self, expected: &Expected<'_>) -> Check {
        let facts = self.facts();
        let mut detail = Vec::new();
        if let Some(root) = facts.root {
            detail.push(format!("project {} at {}", facts.label(), root.display()));
        }
        detail.push(
            match self.source {
                ConnectionSource::Explicit => "chosen on the command line",
                ConnectionSource::Env => "chosen by TAURI_CONNECTOR_PORT",
                ConnectionSource::PidFile => "found through its PID file",
                ConnectionSource::PortScan => "found by asking the default ports",
            }
            .to_string(),
        );
        let app = format!("App: {}", self.label());
        let is_own = self.is_of(expected.project);
        let Some(project) = expected.project.filter(|_| is_own != Some(true)) else {
            return Check::ok(app).with_detail(detail.join("\n"));
        };
        detail.push(format!("the project here is {}", describe(project)));
        let first = match self.source {
            ConnectionSource::Env => "unset TAURI_CONNECTOR_PORT, then ",
            ConnectionSource::Explicit => "drop the connection flags, then ",
            _ => "",
        };
        let start = format!("{first}start this project's app:\n  $ {}", expected.start);
        let check = if is_own.is_some() {
            Check::fail(format!("{app} is not the app of this project"), start)
        } else {
            detail.push(if facts.app_id.is_none() {
                "it does not say which one it is: a plugin before 0.16 cannot, and one that wants a token does so with TAURI_CONNECTOR_WORKFLOW_TOKEN set".to_string()
            } else if project.app_id().is_none() {
                let config = project.rel(&project.config_file);
                format!("{config} has no `identifier` to compare")
            } else {
                "no config file here has its identifier".to_string()
            });
            Check::warn(
                format!("{app} may not be the app of this project"),
                format!("if it is not, {start}"),
            )
        };
        check.with_detail(detail.join("\n"))
    }

    /// Check the parts of the connector. Also returns who answers on the
    /// app's MCP port.
    async fn checks(&mut self, expected: &Expected<'_>) -> (Vec<Check>, Option<McpPortOwner>) {
        let mut checks = Vec::new();
        if let Some(record) = &self.record {
            checks.push(check_record(record, expected));
        }
        let (host, port) = (&self.host, self.port);
        checks.push(Check::ok(format!("WebSocket ws://{host}:{port} reachable")));
        match bridge_status(host, port).await {
            Ok(status) => {
                let clients = status["clients"].as_array().map_or(0, Vec::len);
                let pending = status["pending"].as_u64().unwrap_or(0);
                checks.push(
                    Check::ok("Bridge status command reachable").with_detail(format!(
                        "{clients} webview bridge client(s), pending {pending}"
                    )),
                );
                if clients == 0 {
                    checks.push(no_bridge_clients(status["bridge_port"].as_u64()));
                }
                // An app that wants a token before it says who it is still
                // tells this.
                let version = status["pluginVersion"].as_str().map(str::to_string);
                self.plugin_version = self.plugin_version.take().or(version);
            }
            Err(e) => checks.push(
                Check::fail(
                    "The connector does not answer `bridge_status`",
                    "restart the app, then run doctor again",
                )
                .with_detail(e),
            ),
        }
        checks.extend(self.version(expected));

        let served = match &self.record {
            Some(ConnectorInstance {
                mcp_port: Some(mcp_port),
                ..
            }) => {
                let probe = probe_mcp_streamable(host, *mcp_port).await;
                let url = format!("http://{host}:{mcp_port}/mcp");
                match probe {
                    Ok(probe) => {
                        checks.push(
                            Check::ok(format!("MCP Streamable HTTP {url} protocol OK"))
                                .with_detail(format!("protocol {}", probe.protocol_version)),
                        );
                        Some(
                            probe
                                .app
                                .map_or(McpPortOwner::Unidentified, McpPortOwner::App),
                        )
                    }
                    Err(e) => {
                        checks.push(
                            Check::fail(
                                format!("MCP Streamable HTTP {url} protocol failed"),
                                "restart the app; if this stays, the `[connector][mcp]` lines in its output name the reason",
                            )
                            .with_detail(e),
                        );
                        Some(McpPortOwner::Unreachable)
                    }
                }
            }
            Some(_) => {
                checks.push(
                    Check::info(
                        "The app serves no MCP",
                        "ConnectorBuilder::disable_mcp() turns it off. If that is not wanted, no port of its range was free: the `[connector][mcp]` lines in the app's output say so",
                    ),
                );
                None
            }
            None => {
                checks.push(Check::info(
                    "MCP server not checked",
                    "only the app's .connector.json names its MCP port, and there is none on this machine for it",
                ));
                None
            }
        };
        (checks, served)
    }

    fn version(&self, expected: &Expected<'_>) -> Vec<Check> {
        let source = expected.plugin_source(self.facts().root);
        let Some(version) = &self.plugin_version else {
            return vec![Check::warn(
                "Plugin version unknown",
                versions::plugin_update_fix(source),
            )
            .with_detail("the app does not report it, as plugins before 0.17.5 do")];
        };
        let warnings = versions::warnings(&[], Some(version), None, source);
        if warnings.is_empty() {
            vec![Check::ok(format!(
                "Plugin version {version} matches the CLI"
            ))]
        } else {
            version_checks(warnings)
        }
    }
}

/// The record that describes `app`: one the survey found or, for an app of
/// another project, one from there.
fn record_of(app: &ResolvedConnection, rows: &[InstanceStatus]) -> Option<ConnectorInstance> {
    let recorded = |row: &&InstanceStatus| !row.instance.pid_file.as_os_str().is_empty();
    let rows = || rows.iter().filter(recorded);
    let Some(identity) = &app.identity else {
        // It cannot prove that the record which names its port is its own.
        let row = rows().find(|row| {
            row.instance.ws_port == app.port && (row.unauthorized || row.legacy_plugin)
        })?;
        return Some(row.instance.clone());
    };
    let app_id = Some(identity.app_id.as_str());
    let dirs = [&identity.project_root, &identity.workspace_path];
    let elsewhere = dirs
        .into_iter()
        .flatten()
        .flat_map(|dir| discovery::discover_instances(dir, app_id, None))
        .chain(discovery::app_data_instances(app_id));
    app.instance
        .clone()
        .into_iter()
        .chain(rows().map(|row| row.instance.clone()))
        .chain(elsewhere)
        .find(|record| discovery::validate_identity(identity, None, None, Some(record)).is_ok())
}

/// What the running app is compared with.
pub(super) struct Expected<'a> {
    pub(super) project: Option<&'a Project>,
    /// The command that starts the app with the connector in it.
    pub(super) start: &'a str,
    /// The connection flags name an app.
    pub(super) asked: bool,
    /// The PID file that a flag or a variable names.
    pub(super) pid_file: Option<&'a Path>,
    pub(super) clients: &'a Clients,
}

impl Expected<'_> {
    /// Whether `row` comes from a record of the app that is looked for.
    fn is_recorded(&self, row: &InstanceStatus) -> bool {
        let record = &row.instance;
        let recorded = !record.pid_file.as_os_str().is_empty();
        let facts = ProjectFacts::of(None, Some(record));
        let fits = |project: &Project| project.owns(&facts, Some(record)) != Some(false);
        recorded && (self.pid_file.is_some() || self.project.is_none_or(fits))
    }

    /// How the app at `root` gets its plugin.
    fn plugin_source(&self, root: Option<&Path>) -> PluginSource {
        let here = self.project.map(|project| project.app.as_path());
        let dir = root.filter(|root| root.is_dir()).or(here);
        dir.map_or(PluginSource::Unknown, versions::plugin_source)
    }
}

pub(super) async fn section(
    survey: &Survey,
    mut app: Option<&mut App>,
    expected: &Expected<'_>,
) -> Section {
    let failure = match &app {
        Some(app) if app.is_of(expected.project) == Some(true) => None,
        _ => startup_failure(&survey.instances, expected),
    };
    let mut checks = Vec::new();
    let mut served = None;
    if let Some(failure) = failure {
        // Whatever answers on the port it tried is another app: checking that
        // one would report a healthy connector that is not this app's.
        checks.push(failure);
        app = None;
    } else if let Some(app) = app.as_deref_mut() {
        checks.push(app.check(expected));
        let (more, owner) = app.checks(expected).await;
        checks.extend(more);
        served = app.mcp_port().zip(owner);
    } else if let Err(error) = &survey.resolved {
        checks.push(unavailable(error, &survey.instances, expected));
    }

    let own = app.as_deref();
    let own = own.filter(|app| app.is_of(expected.project) != Some(false));
    for (place, port) in expected.clients.ports() {
        let owner = match &served {
            Some((served, owner)) if *served == port => owner.clone(),
            _ => match probe_mcp_streamable("127.0.0.1", port).await {
                Ok(probe) => probe
                    .app
                    .map_or(McpPortOwner::Unidentified, McpPortOwner::App),
                Err(_) => McpPortOwner::Unreachable,
            },
        };
        checks.extend(check_client_port(place, port, expected, own, &owner));
    }
    Section {
        name: "Runtime",
        checks,
    }
}

/// The app that is looked for, if it runs without its connector.
fn startup_failure(rows: &[InstanceStatus], expected: &Expected<'_>) -> Option<Check> {
    let row = rows
        .iter()
        .find(|row| row.state() == "failed" && expected.is_recorded(row))?;
    Some(
        Check::fail(
            "Connector did not start in the running app",
            "free the port (or pick another with TAURI_CONNECTOR_PORT / TAURI_CONNECTOR_MCP_PORT / TAURI_CONNECTOR_BRIDGE_PORT, or a range with *_PORT_RANGE), then restart the app; `tauri-connector status` lists every running connector and its port",
        )
        .with_detail(row.instance.startup_error.clone()?),
    )
}

/// Why there is no app to check, and what to do about it.
fn unavailable(error: &str, rows: &[InstanceStatus], expected: &Expected<'_>) -> Check {
    if let Some(path) = expected.pid_file {
        if discovery::discover_instances(path, None, Some(path)).is_empty() {
            return Check::fail(
                format!("PID file {} unreadable", path.display()),
                "check the path, or drop --pid-file / TAURI_CONNECTOR_PID_FILE to search the project's target directories",
            );
        }
    }
    let error = ConnectorError::parse(error);
    let reason = error.to_string();
    let reason = reason
        .strip_prefix(&format!("{}: ", error.code()))
        .unwrap_or(&reason);
    let start = format!(
        "start the app with the connector in it:\n  $ {}",
        expected.start
    );
    let not_running = matches!(
        error.code(),
        "app_not_found" | "stale_pid_file" | "project_mismatch"
    );
    let mut silent = rows
        .iter()
        .filter(|row| not_running && row.pid_alive && row.stale && expected.is_recorded(row));
    if let Some(row) = silent.next() {
        return Check::fail(
            format!(
                "The connector of process {} does not answer",
                row.instance.pid
            ),
            format!("close that process if it is the app, then {start}"),
        )
        .with_detail(row.error.clone().unwrap_or_default());
    }
    // The app was found, but it is paused or busy. The reason names its port.
    let is_silent = |row: &InstanceStatus| {
        row.state() == "unresponsive" && reason.contains(&row.instance.ws_port.to_string())
    };
    if rows.iter().any(is_silent) {
        return Check::fail(
            "The app runs but does not answer",
            format!("continue it if a debugger has paused it, then run this again; if that does not help, close it and {start}"),
        )
        .with_detail(reason);
    }
    let list = "`tauri-connector status` lists the running apps";
    let (label, fix) = match error.code() {
        _ if not_running && expected.asked => (
            "No running app matches the connection flags",
            format!("{list}. If it is not among them, {start}"),
        ),
        _ if not_running => ("No running app with the connector found", start),
        "ambiguous_app" => (
            "Several running apps match",
            format!("choose one with --project, --app-instance-id or --port; {list}"),
        ),
        "unauthorized" => (
            "The app wants a token before it says who it is",
            "set TAURI_CONNECTOR_WORKFLOW_TOKEN to the app's workflow token, or pass --port to do without".into(),
        ),
        "capability_unavailable" => (
            "The app's plugin is too old to say which app it is",
            versions::plugin_update_fix(expected.plugin_source(None)),
        ),
        "connection_failed" => (
            "Nothing answers on the port asked for",
            format!("{list}. Drop --port / TAURI_CONNECTOR_PORT to look for the app on every port, or {start}"),
        ),
        "app_identity_mismatch" | "identity_unavailable" => (
            "Another app answers on the port asked for",
            format!("{list} with their ports"),
        ),
        "invalid_arguments" => (
            "The connection flags or variables are not valid",
            "correct them; `tauri-connector --help` describes the flags".into(),
        ),
        _ => ("The app could not be checked", start),
    };
    Check::fail(label, fix).with_detail(reason)
}

/// The app's `.connector.json` has what other commands read from it.
fn check_record(record: &ConnectorInstance, expected: &Expected<'_>) -> Check {
    let file = match expected.project {
        Some(project) => project.rel(&record.pid_file),
        None => record.pid_file.display().to_string(),
    };
    let missing: Vec<&str> = [
        ("bridge_port", record.bridge_port.is_none()),
        (
            "app_name",
            record.app_name.as_deref().unwrap_or("").is_empty(),
        ),
        ("app_id", record.app_id.as_deref().unwrap_or("").is_empty()),
        ("log_dir", record.log_dir.is_none()),
    ]
    .into_iter()
    .filter_map(|(field, missing)| missing.then_some(field))
    .collect();
    if missing.is_empty() {
        return Check::ok(format!("PID file: {file}"));
    }
    Check::warn(
        format!("PID file {file} has no {}", missing.join(", ")),
        "restart the app with the current tauri-plugin-connector; older ones write fewer fields",
    )
}

fn no_bridge_clients(bridge_port: Option<u64>) -> Check {
    let bridge = bridge_port.map_or_else(|| "<port>".to_string(), |port| port.to_string());
    Check::warn(
        "No webview bridge clients connected",
        format!("open a window of the app. If one is open, `tauri-connector runtime-health` tells whether its page answers: a page whose Content-Security-Policy blocks ws://127.0.0.1:{bridge} is reached through Tauri's IPC instead"),
    )
}

/// Unlike most commands, this one never waits: a window that something else
/// holds, a workflow say, is no problem of the setup.
async fn bridge_status(host: &str, port: u16) -> Result<Value, String> {
    let mut client = ConnectorClient::new();
    tokio::time::timeout(Duration::from_secs(2), client.connect(host, port))
        .await
        .map_err(|_| "connect timed out after 2s".to_string())??;
    let command = json!({ "type": "bridge_status" });
    let status = client.send_with_timeout(command, 2_000).await;
    client.disconnect().await;
    status
}

/// What answered on the port an MCP client is set to.
#[derive(Debug, Clone, PartialEq)]
enum McpPortOwner {
    /// Nothing speaks MCP there.
    Unreachable,
    /// An MCP server answered without naming its app (older plugin or token set).
    Unidentified,
    App(ServedApp),
}

/// `com.example.app at /src/app`.
fn describe(project: &Project) -> String {
    let root = project.root.display();
    match project.app_id() {
        Some(id) => format!("{id} at {root}"),
        None => format!("at {root}"),
    }
}

fn describe_served(app: &ServedApp) -> String {
    let mut out = match &app.app_name {
        Some(name) => format!("{name} ({})", app.app_id),
        None => app.app_id.clone(),
    };
    if let Some(pid) = app.pid {
        out.push_str(&format!(", pid {pid}"));
    }
    match (&app.project_name, &app.project_root) {
        (Some(name), Some(root)) => {
            out.push_str(&format!(", project {name} at {}", root.display()))
        }
        (Some(name), None) => out.push_str(&format!(", project {name}")),
        _ => {}
    }
    out
}

/// How to keep an app's MCP port stable when several apps share the
/// default ranges: two apps can swap ports when both restart.
const STABLE_PORT_HINT: &str = "Plugins 0.17.8+ reuse the ports each app bound last time (`.tauri-connector/ports.json` in its app data dir), so two apps on the default ranges keep their ports after one run together; older plugins hand out ports in start order. To guarantee a port, pin it exactly with TAURI_CONNECTOR_MCP_PORT / ConnectorBuilder::mcp_port(...) (a busy exact port fails instead of moving), or give each app its own ConnectorBuilder::mcp_port_range(...)";

/// Does the port that `place` sends an MCP client to belong to the app of
/// this project? `own` is that app, if it runs.
fn check_client_port(
    place: &str,
    port: u16,
    expected: &Expected<'_>,
    own: Option<&App>,
    owner: &McpPortOwner,
) -> Option<Check> {
    let own_port = own.and_then(App::mcp_port).filter(|own| *own != port);
    // A session can override the shared checkout's endpoint. Selecting a
    // WebSocket port alone says nothing about how the MCP port was bound.
    if let (Some(app), Some(bound)) = (own, own_port) {
        let source = app
            .record
            .as_ref()
            .and_then(|record| record.mcp_port_source.as_deref());
        if source == Some(connector_client::ports::MCP_PORT_VAR) {
            return Some(Check::warn(
                format!("{place} points at MCP port {port}, but TAURI_CONNECTOR_MCP_PORT overrides it for {} on port {bound}", app.label()),
                format!("keep {place} for the default setup. For this session use http://127.0.0.1:{bound}/mcp"),
            ));
        }
    }
    let fix = match own_port {
        Some(own_port) => format!(
            "set the url in {place} to this app's MCP endpoint, then restart the MCP client:\n  \"url\": \"http://127.0.0.1:{own_port}/mcp\"\n{STABLE_PORT_HINT}"
        ),
        None => format!(
            "start this project's app and run doctor again: it names the app's MCP port, to set in {place}. {STABLE_PORT_HINT}"
        ),
    };
    if let McpPortOwner::App(app) = owner {
        let served = describe_served(app);
        let facts = app.facts();
        let (is_own, here) = match (own, expected.project) {
            (Some(own), _) if own.facts().same_app(&facts) => (Some(true), String::new()),
            (_, Some(project)) => (project.owns(&facts, None), describe(project)),
            // Without a project, all of this is at least about one app.
            (own, None) => {
                let own = own.filter(|own| own.facts().app_id.is_some())?;
                (Some(false), own.label())
            }
        };
        let label = |owner: &str| format!("{place} port {port} {owner}: {served}");
        let detail = format!("the app here is {here}");
        return Some(match is_own {
            Some(true) => Check::ok(label("is served by this app")),
            Some(false) => Check::fail(label("belongs to another app"), fix).with_detail(detail),
            None => Check::warn(
                label("may belong to another app"),
                format!("if it does, {fix}"),
            )
            .with_detail(detail),
        });
    }
    let own = own?;
    if own.record.is_some() && own.mcp_port().is_none() {
        return Some(Check::warn(
            format!("{place} points at MCP port {port}, but {} serves no MCP", own.label()),
            "turn MCP on in the app's ConnectorBuilder or free a port for it, or use the standalone server `tauri-connector-mcp`",
        ));
    }
    let own_port = own_port?;
    let answered = match owner {
        McpPortOwner::Unidentified => "another MCP server answers there",
        _ => "nothing answers there",
    };
    Some(Check::fail(
        format!(
            "{place} points at MCP port {port}, but {} serves MCP on {own_port}; {answered}",
            own.label()
        ),
        fix,
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::mcp_config::Clients;
    use super::super::project::tests::{workspace, Fixture};
    use super::super::Status;
    use super::*;

    const START: &str = "bun run tauri:dev";

    fn identity(app_id: &str, root: Option<&Path>) -> AppIdentity {
        AppIdentity {
            app_instance_id: "one".into(),
            app_id: app_id.into(),
            pid: 42,
            started_at: 1,
            app_name: Some("App".into()),
            project_name: root.map(|_| "app".into()),
            project_root: root.map(Path::to_path_buf),
            plugin_version: Some(versions::CLI_VERSION.into()),
            ..AppIdentity::default()
        }
    }

    /// The record of the app that [`identity`] describes.
    fn record(app_id: &str, root: Option<&Path>, mcp_port: Option<u16>) -> ConnectorInstance {
        ConnectorInstance {
            pid: 42,
            ws_port: 9555,
            mcp_port,
            mcp_port_source: None,
            bridge_port: Some(9300),
            app_name: Some("App".into()),
            app_id: Some(app_id.into()),
            app_instance_id: Some("one".into()),
            log_dir: Some(PathBuf::from("logs")),
            exe: None,
            started_at: Some(1),
            pid_file: PathBuf::from("target").join(".connector.json"),
            project_name: None,
            project_root: root.map(Path::to_path_buf),
            cargo_package: None,
            startup_error: None,
        }
    }

    fn row(instance: ConnectorInstance, error: Option<&str>) -> InstanceStatus {
        InstanceStatus {
            pid_alive: true,
            ws_reachable: error.is_none(),
            unauthorized: false,
            legacy_plugin: false,
            stale: error.is_some(),
            error: error.map(str::to_string),
            identity: None,
            project: "app".into(),
            instance,
        }
    }

    fn app(app_id: &str, root: Option<&Path>, record: Option<ConnectorInstance>) -> App {
        App {
            host: "127.0.0.1".into(),
            port: 9555,
            source: ConnectionSource::PidFile,
            identity: Some(identity(app_id, root)),
            record,
            plugin_version: None,
        }
    }

    fn expected<'a>(project: Option<&'a Project>, clients: &'a Clients) -> Expected<'a> {
        Expected {
            project,
            start: START,
            asked: false,
            pid_file: None,
            clients,
        }
    }

    /// Two projects beside each other.
    fn projects(name: &str) -> (Fixture, PathBuf, PathBuf) {
        let fixture = Fixture::new(
            name,
            &[
                (
                    "app/src-tauri/tauri.conf.json",
                    r#"{ "identifier": "com.example.app" }"#,
                ),
                (
                    "other/src-tauri/tauri.conf.json",
                    r#"{ "identifier": "com.example.other" }"#,
                ),
            ],
        );
        let (own, other) = (fixture.0.join("app"), fixture.0.join("other"));
        (fixture, own, other)
    }

    #[test]
    fn an_app_of_another_project_fails() {
        let (fixture, own, other) = projects("runtime-app");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let expected = expected(Some(&project), &clients);
        let check = |id: &str, root: Option<&Path>| app(id, root, None).check(&expected);

        let same = check("com.example.app", Some(&own));
        assert_eq!(same.status, Status::Ok);
        assert_eq!(same.label, "App: App (com.example.app), pid 42");
        let detail = same.detail.unwrap();
        assert!(detail.contains(&own.display().to_string()), "{detail}");
        for app in [
            check("com.example.app", Some(&other)),
            // An older plugin does not say where its project is.
            check("com.example.other", None),
        ] {
            assert_eq!(app.status, Status::Fail, "{}", app.label);
            assert!(app.label.ends_with("is not the app of this project"));
            assert!(app.fix.unwrap().contains(START));
            let detail = app.detail.unwrap();
            let here = format!("the project here is com.example.app at {}", own.display());
            assert!(detail.ends_with(&here), "{detail}");
        }
        assert_eq!(check("com.example.app", None).status, Status::Ok);
        // A folder that is not here is one of another machine.
        let elsewhere = fixture.0.join("elsewhere");
        assert_eq!(
            check("com.example.app", Some(&elsewhere)).status,
            Status::Ok
        );
    }

    #[test]
    fn another_app_of_the_same_workspace_fails() {
        let fixture = workspace("runtime-workspace");
        let project = fixture.locate("apps/b").unwrap();
        let clients = Clients::default();
        let expected = expected(Some(&project), &clients);
        // Started from `target/`, both name the workspace as their folder.
        let root = Some(&*fixture.0);
        let check = |id: &str| {
            let app = app(id, root, None).check(&expected);
            let port = check_client_port(".mcp.json", 9556, &expected, None, &served(id, root));
            (app.status, port.unwrap().status)
        };
        assert_eq!(check("com.example.b"), (Status::Ok, Status::Ok));
        assert_eq!(check("com.example.a"), (Status::Fail, Status::Fail));
        // Its code has set the identifier: it can be this app.
        assert_eq!(check("com.example.debug"), (Status::Warn, Status::Warn));
    }

    #[test]
    fn an_app_that_may_be_another_one_is_a_warning_with_the_reason() {
        let fixture = workspace("runtime-unknown");
        let clients = Clients::default();
        let root = Some(&*fixture.0);
        let check = |app: &App| {
            let project = fixture.locate("apps/b").unwrap();
            let check = app.check(&expected(Some(&project), &clients));
            assert_eq!(check.status, Status::Warn, "{}", check.label);
            let label = "may not be the app of this project";
            assert!(check.label.ends_with(label), "{}", check.label);
            let fix = check.fix.unwrap();
            assert!(fix.starts_with("if it is not, start"), "{fix}");
            check.detail.unwrap().lines().last().unwrap().to_string()
        };
        let reason = check(&app("com.example.debug", root, None));
        assert_eq!(reason, "no config file here has its identifier");
        let mut silent = app("", None, None);
        silent.identity = None;
        let reason = check(&silent);
        assert!(
            reason.contains("TAURI_CONNECTOR_WORKFLOW_TOKEN"),
            "{reason}"
        );
        fixture.write("apps/b/src-tauri/tauri.conf.json", "{}");
        let reason = check(&app("com.example.b", root, None));
        assert!(
            reason.ends_with("tauri.conf.json has no `identifier` to compare"),
            "{reason}"
        );
    }

    #[test]
    fn an_app_that_a_variable_chose_names_the_variable() {
        let (fixture, _, other) = projects("runtime-env");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let mut app = app("com.example.other", Some(&other), None);
        app.source = ConnectionSource::Env;
        let check = app.check(&expected(Some(&project), &clients));
        assert_eq!(check.status, Status::Fail);
        assert!(check.fix.unwrap().starts_with("unset TAURI_CONNECTOR_PORT"));
    }

    #[test]
    fn a_connector_that_did_not_start_fails_without_checking_another_app() {
        let (fixture, own, other) = projects("runtime-failed");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let expected = expected(Some(&project), &clients);
        let mut failed = record("com.example.app", Some(&own), None);
        failed.startup_error = Some("WebSocket server: port 9555 is in use".into());
        let rows = vec![row(failed.clone(), Some("its connector did not start"))];

        // Nothing else runs, or the app that has the port was found instead.
        let resolved = |root: &Path| ResolvedConnection {
            host: "127.0.0.1".into(),
            port: 9555,
            source: ConnectionSource::PortScan,
            instance: None,
            identity: Some(identity("com.example.other", Some(root))),
        };
        // It does not say who it is, but this project's app is known to run.
        let unknown = ResolvedConnection {
            identity: None,
            ..resolved(&other)
        };
        for resolved in [
            Err("stale_pid_file: x".to_string()),
            Ok(resolved(&other)),
            Ok(unknown),
        ] {
            let survey = Survey {
                host: "127.0.0.1".into(),
                resolved,
                instances: rows.clone(),
            };
            let mut app = App::of(&survey);
            let section = block_on(section(&survey, app.as_mut(), &expected));
            assert_eq!(section.checks.len(), 1, "only the startup failure");
            let check = &section.checks[0];
            assert_eq!(check.status, Status::Fail);
            assert_eq!(check.label, "Connector did not start in the running app");
            assert!(check.detail.as_deref().unwrap().contains("is in use"));
        }
        // The failure of another project's app is not reported here.
        failed.project_root = Some(other);
        assert!(startup_failure(&[row(failed, Some("x"))], &expected).is_none());
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn every_reason_for_no_app_has_its_repair() {
        let (fixture, own, _) = projects("runtime-none");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let mut expected = expected(Some(&project), &clients);
        for (error, label, fix) in [
            (
                "app_not_found: no running connector app found",
                "No running app with the connector found",
                START,
            ),
            (
                "stale_pid_file: x records pid 1",
                "No running app with the connector found",
                START,
            ),
            (
                "project_mismatch: the only running app is Y",
                "No running app with the connector found",
                START,
            ),
            (
                "ambiguous_app: 2 verified candidates []",
                "Several running apps match",
                "--project",
            ),
            (
                "unauthorized: x",
                "The app wants a token before it says who it is",
                "TAURI_CONNECTOR_WORKFLOW_TOKEN",
            ),
            (
                "capability_unavailable: x",
                "The app's plugin is too old to say which app it is",
                "cargo update",
            ),
            (
                "connection_failed: x",
                "Nothing answers on the port asked for",
                START,
            ),
            (
                "app_identity_mismatch: x",
                "Another app answers on the port asked for",
                "tauri-connector status",
            ),
            (
                "invalid_arguments: port must be nonzero",
                "The connection flags or variables are not valid",
                "--help",
            ),
        ] {
            let check = unavailable(error, &[], &expected);
            assert_eq!(check.status, Status::Fail, "{error}");
            assert_eq!(check.label, label, "{error}");
            assert!(check.fix.unwrap().contains(fix), "{error}");
            // The code is for programs.
            let (_, reason) = error.split_once(": ").unwrap();
            assert_eq!(check.detail.as_deref(), Some(reason));
        }

        // The process runs, but nobody answers for it.
        let mut silent = [row(
            record("com.example.app", Some(&own), None),
            Some("its endpoint does not answer (refused)"),
        )];
        let check = unavailable("app_not_found: x", &silent, &expected);
        assert_eq!(check.label, "The connector of process 42 does not answer");
        assert!(check.detail.unwrap().contains("does not answer (refused)"));

        // It is paused or busy: found by its record, or asked for by its port.
        silent[0].stale = false;
        for (reason, label) in [
            (
                "App (com.example.app) pid 42 on port 9555: the app runs but did not answer",
                "The app runs but does not answer",
            ),
            (
                "no answer from 127.0.0.1:9555",
                "The app runs but does not answer",
            ),
            (
                "no answer from 127.0.0.1:9600",
                "Nothing answers on the port asked for",
            ),
        ] {
            let error = format!("connection_failed: {reason}");
            let check = unavailable(&error, &silent, &expected);
            assert_eq!(check.label, label);
            assert_eq!(check.detail.as_deref(), Some(reason));
            assert!(check.fix.unwrap().contains(START));
        }

        expected.asked = true;
        let check = unavailable("app_not_found: no matching app", &[], &expected);
        assert_eq!(check.label, "No running app matches the connection flags");
        assert!(check.fix.unwrap().contains(START));
        let missing = own.join("nope.json");
        expected.pid_file = Some(&missing);
        let check = unavailable("app_not_found: x", &[], &expected);
        assert!(
            check.label.ends_with("nope.json unreadable"),
            "{}",
            check.label
        );
    }

    #[test]
    fn the_record_of_an_app_found_by_its_port_is_the_one_that_fits() {
        let (_fixture, own, _) = projects("runtime-record");
        let resolved = |identity| ResolvedConnection {
            host: "127.0.0.1".into(),
            port: 9555,
            source: ConnectionSource::Explicit,
            instance: None,
            identity,
        };
        let id = "com.example.app";
        let ours = record(id, Some(&own), Some(9556));
        let mut restarted = ours.clone();
        restarted.started_at = Some(2);
        // A row without a file only repeats what the app said.
        let mut scanned = ours.clone();
        (scanned.pid_file, scanned.mcp_port) = (PathBuf::new(), None);
        let rows = [scanned, restarted, ours].map(|record| row(record, None));
        let found = record_of(&resolved(Some(identity(id, Some(&own)))), &rows);
        assert_eq!(found.and_then(|record| record.mcp_port), Some(9556));

        // An app that does not say who it is: the record that names its port.
        let mut rows = rows.map(|mut row| {
            row.unauthorized = true;
            row
        });
        rows[1].instance.ws_port = 9560;
        let found = record_of(&resolved(None), &rows);
        assert_eq!(found.and_then(|record| record.mcp_port), Some(9556));
        rows[2].unauthorized = false;
        assert!(record_of(&resolved(None), &rows).is_none());
    }

    #[test]
    fn an_app_without_a_reported_version_does_not_match_the_cli() {
        let clients = Clients::default();
        let expected = expected(None, &clients);
        let mut app = app("com.example.app", None, None);
        let found = app.version(&expected);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].status, Status::Warn);
        assert_eq!(found[0].label, "Plugin version unknown");
        assert!(found[0].fix.as_deref().unwrap().contains("cargo update"));
        app.plugin_version = Some("0.1.0".into());
        let found = app.version(&expected);
        assert_eq!(found[0].status, Status::Warn);
        assert!(found[0].label.contains("newer than"), "{}", found[0].label);
        app.plugin_version = Some(versions::CLI_VERSION.into());
        assert_eq!(app.version(&expected)[0].status, Status::Ok);
    }

    fn served(app_id: &str, root: Option<&Path>) -> McpPortOwner {
        McpPortOwner::App(ServedApp {
            app_id: app_id.into(),
            app_name: Some("Other".into()),
            pid: Some(7),
            project_name: root.map(|_| "other".into()),
            project_root: root.map(Path::to_path_buf),
        })
    }

    #[test]
    fn only_a_session_override_excuses_a_different_configured_port() {
        let clients = Clients::default();
        let expected = expected(None, &clients);
        let id = "com.example.app";
        let mut own = app(id, None, Some(record(id, None, Some(23894))));
        own.source = ConnectionSource::Explicit;
        own.port = 23893;
        let check = |own: &App| {
            check_client_port(
                ".mcp.json",
                9558,
                &expected,
                Some(own),
                &McpPortOwner::Unreachable,
            )
            .unwrap()
        };
        assert_eq!(check(&own).status, Status::Fail);
        own.record.as_mut().unwrap().mcp_port_source = Some("TAURI_CONNECTOR_MCP_PORT".into());
        let found = check(&own);
        assert_eq!(found.status, Status::Warn);
        assert!(found.label.contains("TAURI_CONNECTOR_MCP_PORT"));
        assert!(found.fix.unwrap().contains("23894/mcp"));
        assert!(check_client_port(
            ".mcp.json",
            23894,
            &expected,
            Some(&own),
            &McpPortOwner::Unreachable
        )
        .is_none());
    }

    #[test]
    fn a_client_port_of_another_app_fails_with_the_right_url() {
        let (fixture, own_root, _) = projects("runtime-port");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let expected = expected(Some(&project), &clients);
        let id = "com.example.app";
        let own = app(id, Some(&own_root), Some(record(id, None, Some(9601))));
        let check = |port, own, owner: &McpPortOwner| {
            check_client_port(".mcp.json", port, &expected, own, owner)
        };

        let other = served("com.example.other", None);
        let found = check(9556, Some(&own), &other).unwrap();
        assert_eq!(found.status, Status::Fail);
        assert!(found
            .label
            .contains("belongs to another app: Other (com.example.other)"));
        assert!(found
            .fix
            .unwrap()
            .contains(r#""url": "http://127.0.0.1:9601/mcp""#));
        // Not running: says how to find the port, and how to keep it.
        let found = check(9556, None, &other).unwrap();
        assert_eq!(found.status, Status::Fail);
        let fix = found.fix.unwrap();
        for part in ["mcp_port_range", "ports.json", "TAURI_CONNECTOR_MCP_PORT"] {
            assert!(fix.contains(part), "{fix}");
        }
        assert_eq!(
            check(9601, Some(&own), &served(id, None)).unwrap().status,
            Status::Ok
        );
        // An older plugin does not say who it is, but the app's record does.
        let found = check(9556, Some(&own), &McpPortOwner::Unidentified).unwrap();
        assert_eq!(found.status, Status::Fail);
        assert!(
            found.label.contains("serves MCP on 9601"),
            "{}",
            found.label
        );
        // Nothing to compare.
        assert!(check(9556, None, &McpPortOwner::Unidentified).is_none());
        assert!(check(9556, None, &McpPortOwner::Unreachable).is_none());
        // The client waits for a server that the app does not start.
        let silent = app(id, Some(&own_root), Some(record(id, None, None)));
        let found = check(9556, Some(&silent), &McpPortOwner::Unreachable).unwrap();
        assert_eq!(found.status, Status::Warn);
        assert!(found.label.contains("serves no MCP"), "{}", found.label);
    }

    #[test]
    fn without_a_project_a_client_port_is_compared_with_the_app_that_runs() {
        let clients = Clients::default();
        let expected = expected(None, &clients);
        let running = app("com.example.app", None, None);
        let check = |own: Option<&App>, id: &str| {
            let check = check_client_port(".mcp.json", 9556, &expected, own, &served(id, None));
            check.map(|check| check.status)
        };
        let own = Some(&running);
        assert_eq!(check(own, "com.example.app"), Some(Status::Ok));
        assert_eq!(check(own, "com.example.other"), Some(Status::Fail));
        let mut unknown = app("", None, None);
        unknown.identity = None;
        assert_eq!(check(Some(&unknown), "com.example.app"), None);
        assert_eq!(check(None, "com.example.app"), None);
    }

    #[test]
    fn a_client_port_of_another_checkout_of_the_same_app_fails() {
        let (fixture, own, other) = projects("runtime-checkout");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let expected = expected(Some(&project), &clients);
        let check = |id: &str, root: &Path| {
            check_client_port(".mcp.json", 9556, &expected, None, &served(id, Some(root))).unwrap()
        };
        let found = check("com.example.app", &other);
        assert_eq!(found.status, Status::Fail);
        assert!(
            found.label.contains("belongs to another app"),
            "{}",
            found.label
        );
        assert!(found.label.contains("project other at"), "{}", found.label);
        assert_eq!(check("com.example.app", &own).status, Status::Ok);
    }

    #[test]
    fn records_are_checked_for_what_other_commands_read() {
        let (fixture, own, _) = projects("runtime-files");
        let project = fixture.locate("app").unwrap();
        let clients = Clients::default();
        let expected = expected(Some(&project), &clients);
        let mut record = record("com.example.app", None, None);
        record.pid_file = own.join("target").join(".connector.json");
        let found = check_record(&record, &expected);
        assert_eq!(found.status, Status::Ok);
        let shown = Path::new("target").join(".connector.json");
        assert_eq!(found.label, format!("PID file: {}", shown.display()));
        (record.app_id, record.log_dir) = (None, None);
        let found = check_record(&record, &expected);
        assert_eq!(found.status, Status::Warn);
        assert!(
            found.label.ends_with("has no app_id, log_dir"),
            "{}",
            found.label
        );
    }
}
