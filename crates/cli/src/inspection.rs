//! CLI-only formatting and clap adapters; all session state belongs to the application.
use clap::{Args, Subcommand};
use connector_client::{ConnectorClient, ConnectorError};
use serde_json::{json, Value};

#[derive(Debug, Args)]
pub struct PickerStart {
    /// Idempotency key; generated when omitted. Never replay with a different key after an uncertain response.
    #[arg(long)]
    pub request_key: Option<String>,
    #[arg(long,default_value_t=60000,value_parser=clap::value_parser!(u64).range(5000..=120000))]
    pub timeout_ms: u64,
    #[arg(long,value_parser=clap::value_parser!(u64).range(0..=10000))]
    pub wait_ms: Option<u64>,
    /// Skip screenshot capture entirely.
    #[arg(long)]
    pub no_screenshot: bool,
    /// Where the screenshot comes from, as with `screenshot --source`.
    #[arg(long,value_parser=["auto","webview_native","window_native","dom_rendering"],conflicts_with="no_screenshot")]
    pub screenshot_source: Option<String>,
}
#[derive(Debug, Subcommand)]
pub enum PickerCommand {
    /// Start active selection. Returns one app-owned handle; exit 2 means still waiting.
    Start(PickerStart),
    /// Query a retained handle; this never selects or captures again.
    Get {
        picker_id: String,
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u64).range(0..=10000))]
        wait_ms: u64,
    },
    /// Cancel idempotently and report cleanup; selection already committed is retained.
    Cancel { picker_id: String },
}
impl PickerCommand {
    pub fn handle(&self) -> Option<&str> {
        match self {
            Self::Get { picker_id, .. } | Self::Cancel { picker_id } => Some(picker_id),
            _ => None,
        }
    }
}
impl PickerStart {
    pub fn args(self, window: &str, convenience: bool) -> Value {
        let request_key = self
            .request_key
            .unwrap_or_else(connector_client::inspection::new_request_key);
        let mut args = json!({"windowId":window,"requestKey":request_key,"timeoutMs":self.timeout_ms,"captureScreenshot":!self.no_screenshot});
        if !convenience {
            args["action"] = json!("start");
        }
        if let Some(wait) = self.wait_ms {
            args["waitMs"] = json!(wait);
        }
        if let Some(source) = self.screenshot_source {
            args["screenshotSource"] = json!(source);
        }
        args
    }
}
/// Returns the exit code: 2 while the selection is still open.
pub async fn picker(client: &ConnectorClient, args: Value) -> Result<i32, String> {
    let request =
        connector_client::inspection::PickerRequest::parse(&args).map_err(|e| e.to_string())?;
    if let Some(key) = &request.request_key {
        eprintln!("requestKey: {key}; recover this request explicitly after a lost response");
    }
    let report = match client.inspect("webview_select_element", &args).await {
        Ok(report) => report,
        Err(error) => {
            print_json(&picker_failure(&error));
            return Err(error);
        }
    };
    if let Some(id) = report.get("pickerId").and_then(Value::as_str) {
        eprintln!("pickerId: {id}");
    }
    print_json(&report);
    let cancel = request.action == "cancel";
    Ok(connector_client::inspection::picker_exit_code(
        &report, cancel,
    ))
}

/// A failed picker call as JSON for stdout, with its `code` on top.
fn picker_failure(error: &str) -> Value {
    let mut report = serde_json::from_str::<Value>(error)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"status":"failed","error":error}));
    if report["code"].is_null() {
        report["code"] = json!(ConnectorError::parse(error).code());
    }
    report
}

pub async fn lifecycle(
    client: &ConnectorClient,
    command: PickerCommand,
    window: &str,
) -> Result<i32, String> {
    let args = match command {
        PickerCommand::Start(start) => start.args(window, false),
        PickerCommand::Get { picker_id, wait_ms } => {
            json!({"action":"get","pickerId":picker_id,"waitMs":wait_ms})
        }
        PickerCommand::Cancel { picker_id } => json!({"action":"cancel","pickerId":picker_id}),
    };
    picker(client, args).await
}

#[derive(Debug, Subcommand)]
pub enum CaptureCommand {
    /// Start a bounded invoke capture, sharing a single page hook with other sessions.
    Start {
        #[arg(long,default_value="metadata",value_parser=["metadata","preview"])]
        result_policy: String,
        #[arg(long,default_value="metadata",value_parser=["metadata","preview"])]
        argument_policy: String,
        #[arg(long)]
        follow_pages: bool,
        #[arg(long, value_parser = crate::args::names())]
        commands: Vec<Vec<String>>,
    },
    Status {
        capture_session_id: String,
    },
    Stop {
        capture_session_id: String,
    },
}
#[derive(Debug, Args)]
pub struct Query {
    pub capture_session_id: String,
    #[arg(long)]
    /// Opaque nextCursor returned by the previous IPC query; pass it unchanged.
    pub cursor: Option<String>,
    #[arg(long)]
    pub invocation_id: Option<String>,
    #[arg(long,value_parser=["started","succeeded","failed"])]
    pub phase: Option<String>,
    #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=500))]
    pub limit: u64,
    #[arg(long,default_value_t=32768,value_parser=clap::value_parser!(u64).range(1024..=65536))]
    pub max_bytes: u64,
}
pub async fn capture(
    client: &ConnectorClient,
    command: CaptureCommand,
    window: &str,
) -> Result<(), String> {
    let args = match command {
        CaptureCommand::Start {
            result_policy,
            argument_policy,
            follow_pages,
            commands,
        } => {
            let mut options = json!({"resultPolicy":result_policy,"argumentPolicy":argument_policy,"followPages":follow_pages});
            if !commands.is_empty() {
                options["commands"] = json!(commands.concat());
            }
            json!({"action":"start","windowId":window,"options":options})
        }
        CaptureCommand::Status { capture_session_id } => {
            json!({"action":"status","captureSessionId":capture_session_id})
        }
        CaptureCommand::Stop { capture_session_id } => {
            json!({"action":"stop","captureSessionId":capture_session_id})
        }
    };
    call(client, "ipc_capture", &args).await
}
pub async fn query(client: &ConnectorClient, query: Query) -> Result<(), String> {
    let mut args = json!({"captureSessionId":query.capture_session_id,"limit":query.limit,"maxBytes":query.max_bytes});
    if let Some(v) = query.cursor {
        args["cursor"] = json!(v);
    }
    if let Some(v) = query.invocation_id {
        args["invocationId"] = json!(v);
    }
    if let Some(v) = query.phase {
        args["phase"] = json!(v);
    }
    call(client, "ipc_query", &args).await
}
pub async fn call(client: &ConnectorClient, operation: &str, args: &Value) -> Result<(), String> {
    let report = client.inspect(operation, args).await?;
    print_json(&report);
    Ok(())
}
/// `identity`: the plugin's `app_identity`, with an explicit note when the
/// plugin predates `pluginVersion`/`appName` (0.17.5).
pub async fn identity(client: &ConnectorClient) -> Result<(), String> {
    let report = client.inspect("app_identity", &json!({})).await?;
    print_json(&annotate_identity(report));
    Ok(())
}

pub fn annotate_identity(mut report: Value) -> Value {
    if let Some(object) = report.as_object_mut() {
        if !object.contains_key("pluginVersion") {
            object.insert("pluginVersion".into(), Value::Null);
            object.insert(
                "pluginVersionNote".into(),
                json!("this tauri-plugin-connector predates 0.17.5 and does not report its version, app name, or app version; upgrade the plugin to see them"),
            );
        }
    }
    report
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into())
    );
}

#[derive(Debug, Default, Args)]
pub struct ScreenshotOptions {
    /// Take the picture from this source only; auto may fall back to another.
    /// window_native is not available on Windows.
    #[arg(long,value_parser=["auto","webview_native","window_native","dom_rendering"])]
    pub source: Option<String>,
    /// Strict structured locator JSON; conflicts with --selector.
    #[arg(long, conflicts_with = "selector")]
    pub target: Option<String>,
    #[arg(long,value_parser=["required"])]
    pub redaction: Option<String>,
    /// Requires host permission; passive host policy rejects this preparation request.
    #[arg(long)]
    pub allow_window_preparation: bool,
    /// Unminimize, show and focus the window first. A hidden page renders no
    /// frames, so capture otherwise fails with window_not_visible. Off by
    /// default: capture never moves windows.
    #[arg(long)]
    pub bring_to_front: bool,
}
impl ScreenshotOptions {
    /// Only the protected pipeline knows these flags, so nothing else may take
    /// the picture. `--bring-to-front` is a step before it and goes with both.
    pub fn protected_only(&self) -> bool {
        self.source.is_some()
            || self.target.is_some()
            || self.redaction.is_some()
            || self.allow_window_preparation
    }
}

#[cfg(test)]
mod cursor_contract_tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct QueryCli {
        #[command(flatten)]
        query: Query,
    }

    #[test]
    fn ipc_query_cli_accepts_opaque_next_cursor_without_numeric_coercion() {
        // Same process/session/sequence form returned by CaptureStore::query.
        let response = json!({"captureSessionId":"app-instance:capture:session-id","nextCursor":"store-namespace.app-instance:capture:session-id.17"});
        let parsed = QueryCli::try_parse_from([
            "ipc-query",
            response["captureSessionId"].as_str().unwrap(),
            "--cursor",
            response["nextCursor"].as_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(json!(parsed.query.cursor), response["nextCursor"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_notes_an_older_plugin_without_a_version() {
        let old = annotate_identity(json!({"appId":"com.example","pid":1}));
        assert_eq!(old["pluginVersion"], Value::Null);
        assert!(old["pluginVersionNote"]
            .as_str()
            .unwrap()
            .contains("predates 0.17.5"));
        let current = annotate_identity(json!({"appId":"com.example","pluginVersion":"0.17.5"}));
        assert_eq!(current["pluginVersion"], "0.17.5");
        assert!(current.get("pluginVersionNote").is_none());
    }
}
