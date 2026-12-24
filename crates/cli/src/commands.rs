//! CLI command implementations.

use crate::snapshot::{build_resolve_and_act_script, js_string, RefMap, SnapshotRefs};
use connector_client::discovery::{self, ResolvedConnection};
use connector_client::outcome::ExecutionStatus;
use connector_client::{ConnectorClient, ConnectorError};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

mod app;
mod interact;
mod screenshot;
mod snapshot;
pub use app::*;
pub use interact::*;
pub use screenshot::*;
pub use snapshot::*;

static WINDOW_ID: OnceLock<String> = OnceLock::new();

pub fn set_window_id(window_id: String) {
    let _ = WINDOW_ID.set(window_id);
}

fn window_id() -> &'static str {
    WINDOW_ID.get().map(String::as_str).unwrap_or("main")
}

/// Wire command for `execute_js` with a page-side deadline. The default is
/// omitted so older plugins see an unchanged request.
fn execute_js_command(script: &str, page_timeout_ms: u64) -> Value {
    let mut command = json!({ "type": "execute_js", "script": script, "window_id": window_id() });
    if page_timeout_ms != connector_client::DEFAULT_EVAL_TIMEOUT_MS {
        command["timeout_ms"] = json!(page_timeout_ms);
    }
    command
}

/// `exec_js` for a connector-built script that only reads (`get ...`): an
/// unknown outcome (no bridge yet, page reloading) quarantines nothing.
async fn exec_read_js(
    client: &ConnectorClient,
    script: &str,
    page_timeout_ms: u64,
) -> Result<Value, String> {
    let mut command = execute_js_command(script, page_timeout_ms);
    command["read_only"] = json!(true);
    client
        .send_with_timeout(
            command,
            connector_client::eval_client_timeout_ms(Some(page_timeout_ms)),
        )
        .await
}

/// Execute JS in the webview via the connector. `page_timeout_ms` is the
/// plugin's deadline; the client waits a little longer so the plugin's typed
/// timeout (with its requestId) arrives instead of a bare client timeout.
async fn exec_js(
    client: &ConnectorClient,
    script: &str,
    page_timeout_ms: u64,
) -> Result<Value, String> {
    client
        .send_with_timeout(
            execute_js_command(script, page_timeout_ms),
            connector_client::eval_client_timeout_ms(Some(page_timeout_ms)),
        )
        .await
}

/// A page that was handed a script and never answered is often in a background
/// or screen-locked window; say so and name the native remedy. Losing the
/// connection to the app is an unknown outcome too, but not the page's doing.
pub(crate) fn page_silent_hint(error: String) -> String {
    let page_was_silent = ConnectorError::parse(&error)
        .outcome()
        .is_some_and(|outcome| {
            outcome.execution == ExecutionStatus::OutcomeUnknown
                && outcome.dispatch["dispatched"] == json!(true)
        });
    if page_was_silent {
        format!(
            "{error}\n\nhint: the page did not answer. A background, minimized, covered or screen-locked window may stop running page code; run `tauri-connector windows focus` (or pass --bring-to-front), then `tauri-connector resources release --all` if the window was quarantined, and retry"
        )
    } else {
        error
    }
}

/// Connect to the app that discovery resolved, and to no other one.
pub async fn connect(resolved: &ResolvedConnection) -> Result<ConnectorClient, String> {
    let mut client = ConnectorClient::new();
    if let Some(identity) = &resolved.identity {
        client.bind_instance(&identity.app_instance_id)?;
    }
    client
        .connect(&resolved.host, resolved.port)
        .await
        .map_err(|e| {
            format!(
                "Failed to connect to {}:{}: {e}",
                resolved.host, resolved.port
            )
        })?;
    Ok(client)
}

/// The directory where this instance of the app keeps its logs and snapshots,
/// when it is on this machine.
pub fn app_dir(resolved: &ResolvedConnection) -> Option<PathBuf> {
    let reported = resolved.identity.as_ref().and_then(|i| i.log_dir.clone());
    reported
        .or_else(|| resolved.instance.as_ref().and_then(|i| i.log_dir.clone()))
        .or_else(|| recorded_app_dir(resolved))
        .filter(|dir| dir.is_dir())
}

/// Plugins up to 0.17.12 name their directory in the PID file only, and a
/// connection by port reads none: find the file of the app that answered.
fn recorded_app_dir(resolved: &ResolvedConnection) -> Option<PathBuf> {
    let identity = resolved.identity.as_ref()?;
    let cwd = std::env::current_dir().ok()?;
    discovery::discover_instances(&cwd, None, None)
        .into_iter()
        .chain(discovery::app_data_instances(None))
        .find(|record| discovery::validate_identity(identity, None, None, Some(record)).is_ok())?
        .log_dir
}

/// SHA-256 in lower-case hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Repeat an answer's `warnings` on stderr: inside a long report they are easy
/// to miss.
fn print_warnings(report: &Value) {
    for warning in report["warnings"].as_array().into_iter().flatten() {
        eprintln!(
            "warning: {}: {}",
            warning["code"].as_str().unwrap_or("warning"),
            warning["message"].as_str().unwrap_or("")
        );
    }
}

/// `print_json_result`, with the report's `warnings` on stderr too.
fn print_report(result: Result<Value, String>) -> Result<(), String> {
    let report = result?;
    print_warnings(&report);
    print_json_result(Ok(report))
}

fn print_json_result(result: Result<Value, String>) -> Result<(), String> {
    let result = result?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Files that earlier versions stored are found by this text.
    #[test]
    fn a_hash_is_written_as_lower_case_hex() {
        assert_eq!(
            super::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
