//! App-level commands: windows, logs, IPC, events, artifacts, debug, workflows, batches, resources.

use super::interact::{
    older_plugin, require_newer_plugin, require_same_ref, selector_of_ref, target_command,
};
use super::screenshot::label_refs;
use super::snapshot::{is_older_plugin, ref_table, refs_in_text, snapshot_refs};
use super::*;
use crate::args::{LogArgs, RunArgs, RuntimeArgs};
use crate::snapshot::{parse_ref, RefEntry};
use connector_client::batch::ActionLog;
use std::collections::HashSet;

/// `command` with the options that were given. A missing one stays off the
/// wire, so the plugin's default applies.
fn with<const N: usize>(mut command: Value, options: [(&str, Value); N]) -> Value {
    for (name, value) in options {
        if !value.is_null() {
            command[name] = value;
        }
    }
    command
}

/// The words of all lists for one flag, the way the plugin takes them.
fn comma_list(lists: &[Vec<String>]) -> Option<String> {
    (!lists.is_empty()).then(|| lists.concat().join(","))
}

/// Read the log of the run before this one. It takes no plain-text filter, so
/// that has to become a `pattern`.
async fn previous_log<const N: usize>(
    client: &ConnectorClient,
    source: &str,
    lines: usize,
    options: [(&str, Value); N],
) -> Result<Value, String> {
    require_newer_plugin(client, "--previous").await?;
    let command = json!({
        "type": "read_log_file",
        "source": source,
        "lines": lines,
        "previous": true,
    });
    let result = client.send(with(command, options)).await?;
    if let Some(note) = result["note"].as_str() {
        eprintln!("{note}");
    }
    Ok(result)
}

/// The IPC calls of the previous run, each as its last line has it. The log has
/// a line for a call's start and one for its end, with the same `id`. Plugins up
/// to 0.17.12 wrote a single line, without an `id`.
async fn previous_calls(
    client: &ConnectorClient,
    pattern: Option<String>,
    since: Option<u64>,
    limit: usize,
) -> Result<Value, String> {
    let filtered = pattern.is_some();
    let options = [("pattern", json!(pattern)), ("since", json!(since))];
    let mut result = previous_log(client, "ipc", limit.saturating_mul(2), options).await?;
    let fields = result.as_object_mut();
    let Some(Value::Array(lines)) = fields.and_then(|fields| fields.remove("entries")) else {
        return Ok(result);
    };
    let mut seen = HashSet::new();
    let mut calls: Vec<Value> = lines
        .into_iter()
        .rev()
        .filter(|line| {
            let id = line["id"].as_str();
            id.is_none_or(|id| seen.insert(id.to_owned()))
        })
        .collect();
    if filtered {
        // The pattern may fit the line for a call's start and not its last one.
        let ended = ended_calls(client, &calls).await?;
        calls.retain(|call| call["id"].as_str().is_none_or(|id| !ended.contains(id)));
    }
    if calls.len() > limit {
        calls.truncate(limit);
        result["truncated"] = json!(true);
    }
    calls.reverse();
    calls.sort_by_key(|call| call["timestamp"].as_u64());
    result["count"] = json!(calls.len());
    // The name they have without --previous.
    result["events"] = json!(calls);
    Ok(result)
}

/// The ids of those among `calls` that seem to be open and did end.
async fn ended_calls(client: &ConnectorClient, calls: &[Value]) -> Result<HashSet<String>, String> {
    let open: Vec<String> = calls
        .iter()
        .filter(|call| call["status"] == "started")
        .filter_map(|call| call["id"].as_str().map(literal))
        .collect();
    let mut ended = HashSet::new();
    // The plugin refuses a very large pattern.
    for ids in open.chunks(500) {
        let command = json!({
            "type": "read_log_file",
            "source": "ipc",
            "lines": 2 * ids.len(),
            "previous": true,
            "pattern": format!("\"id\":\"(?:{})\"", ids.join("|")),
        });
        let found = client.send(command).await?;
        let lines = found["entries"].as_array().into_iter().flatten();
        let ends = lines.filter(|line| line["status"] != "started");
        ended.extend(ends.filter_map(|line| line["id"].as_str().map(str::to_owned)));
    }
    Ok(ended)
}

/// `command` limited to the entries after `run`'s mark, if it names one.
async fn since_mark(
    client: &ConnectorClient,
    command: Value,
    run: &RunArgs,
) -> Result<Value, String> {
    if run.since_mark.is_some() {
        require_newer_plugin(client, "--since-mark on this log").await?;
    }
    Ok(with(command, [("since_mark", json!(run.since_mark))]))
}

/// Name the logs that go back further than the mark they should start at.
/// Newer plugins refuse a mark they do not know; those up to 0.17.12 ignore it.
fn check_mark(mark: Option<&str>, logs: &[(&str, &Value)]) {
    let Some(mark) = mark else {
        return;
    };
    // `mark_1766500000000_label` was set at that time.
    let set_at = mark.split('_').nth(1).and_then(|time| time.parse().ok());
    let set_at = set_at.unwrap_or(u64::MAX);
    let goes_back = |log: &Value| {
        let lists = ["entries", "events", "logs"].map(|list| log[list].as_array());
        let entries = lists.into_iter().flatten().flatten();
        let mut times = entries.filter_map(|entry| entry["timestamp"].as_u64());
        times.any(|time| time < set_at)
    };
    let ignored = logs.iter().filter(|(_, log)| goes_back(log));
    let ignored: Vec<&str> = ignored.map(|(name, _)| *name).collect();
    if !ignored.is_empty() {
        eprintln!(
            "warning: the app did not apply {mark} to {}, so older entries are included. Plugins up to 0.17.12 ignore a mark they do not know (a restart of the app deletes all marks), and any mark for the console log of a debug snapshot",
            ignored.join(", ")
        );
    }
}

/// A regular expression for lines that contain `text` in any case, which is
/// what `--filter` means.
fn containing(text: &str) -> String {
    format!("(?i){}", literal(text))
}

/// A regular expression for `text` itself.
fn literal(text: &str) -> String {
    let mut pattern = String::new();
    for c in text.chars() {
        // `\<` and `\>` are reserved, and the bare characters are literals.
        if c.is_ascii_punctuation() && !matches!(c, '<' | '>') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

/// Print console logs.
pub async fn logs(client: &ConnectorClient, args: &LogArgs) -> Result<(), String> {
    let level = json!(comma_list(&args.level));
    let result = if args.run.previous {
        let filter = args.filter.as_deref().map(containing);
        let options = [
            ("level", level),
            ("pattern", json!(args.pattern.clone().or(filter))),
            ("window_id", json!(window_id())),
        ];
        previous_log(client, "console", args.lines, options).await?
    } else {
        let command = json!({
            "type": "console_logs",
            "lines": args.lines,
            "window_id": window_id(),
        });
        let options = [
            ("filter", json!(args.filter)),
            ("level", level),
            ("pattern", json!(args.pattern)),
        ];
        let command = since_mark(client, with(command, options), &args.run).await?;
        client.send(command).await?
    };
    print_warnings(&result);
    if result["olderDropped"] == json!(true) {
        eprintln!("Older entries may be missing: the app logged more than it keeps");
    }
    let entries = result["logs"].as_array().or(result["entries"].as_array());
    if let Some(entries) = entries {
        for entry in entries {
            let ts = entry.get("timestamp").and_then(|v| v.as_u64()).unwrap_or(0);
            let lvl = entry.get("level").and_then(|v| v.as_str()).unwrap_or("LOG");
            let msg = entry.get("message").and_then(|v| v.as_str()).unwrap_or("");
            println!(
                "{} {:<5} {msg}",
                format_log_time(ts, &chrono::Local),
                lvl.to_uppercase()
            );
        }
        Ok(())
    } else {
        print_json_result(Ok(result))
    }
}

/// Console timestamps are epoch milliseconds; print them in the caller's local
/// time with the UTC offset so they line up with app and system logs.
fn format_log_time<Tz: chrono::TimeZone>(ms: u64, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match chrono::DateTime::from_timestamp_millis(ms as i64) {
        Some(utc) => utc
            .with_timezone(zone)
            .format("%H:%M:%S%.3f %:z")
            .to_string(),
        None => format!("{ms}ms"),
    }
}

/// Get app backend state.
pub async fn state(client: &ConnectorClient) -> Result<(), String> {
    let result = client.send(json!({ "type": "backend_state" })).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Show bridge connection status.
pub async fn bridge_status(client: &ConnectorClient) -> Result<(), String> {
    let result = client.send(json!({ "type": "bridge_status" })).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// List app windows.
pub async fn windows(client: &ConnectorClient) -> Result<(), String> {
    let result = client.send(json!({ "type": "window_list" })).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Unminimize, show and focus the window natively. Another application may
/// keep the focus; what follows then sees a page that might not render.
async fn raise_window(client: &ConnectorClient) -> Result<Value, String> {
    let command = json!({ "type": "window_focus", "window_id": window_id() });
    let result = client.send(command).await.map_err(window_focus_error)?;
    print_warnings(&result);
    // Plugins up to 0.17.12 only say so in the report.
    if result["focused"] == json!(false) && result["warnings"].is_null() {
        let reason = result["focusError"].as_str();
        eprintln!(
            "warning: window '{}' did not get the focus{}; it may still be covered, and a covered page can stop rendering",
            window_id(),
            reason.map(|reason| format!(" ({reason})")).unwrap_or_default()
        );
    }
    Ok(result)
}

fn window_focus_error(error: String) -> String {
    if ConnectorError::parse(&error).code() == "capability_unavailable" {
        format!(
            "{error}\n\nhint: window focus needs tauri-plugin-connector 0.17.4 or newer in the app"
        )
    } else {
        error
    }
}

/// `windows focus`: bring the window to the front and print its state.
pub async fn window_focus(client: &ConnectorClient) -> Result<(), String> {
    print_json_result(raise_window(client).await)
}

/// `--bring-to-front`: focus the window before the command.
pub async fn focus_window(client: &ConnectorClient) -> Result<(), String> {
    raise_window(client).await.map(|_| ())
}

/// Resize a window.
pub async fn resize(
    client: &ConnectorClient,
    window_id: &str,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let result = client
        .send(json!({
            "type": "window_resize",
            "window_id": window_id,
            "width": width,
            "height": height,
        }))
        .await;
    print_report(result)
}

/// Run a Tauri IPC command as the selected window, for at most `timeout_ms`.
pub async fn ipc_exec(
    client: &ConnectorClient,
    command: &str,
    args_json: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<(), String> {
    let args: Option<Value> = args_json
        .map(|s| serde_json::from_str(s).map_err(|e| format!("Invalid JSON args: {e}")))
        .transpose()?;
    if timeout_ms.is_some() {
        require_newer_plugin(client, "ipc exec --timeout").await?;
    }
    if window_id() != "main" {
        require_newer_plugin(client, "ipc exec in another window than main").await?;
    }
    let command = json!({
        "type": "ipc_execute_command",
        "command": command,
        "window_id": window_id(),
    });
    let options = [("args", json!(args)), ("timeout_ms", json!(timeout_ms))];
    print_json_result(client.send(with(command, options)).await)
}

/// Start or stop IPC monitoring.
pub async fn ipc_monitor(client: &ConnectorClient, action: &str) -> Result<(), String> {
    let result = client
        .send(json!({ "type": "ipc_monitor", "action": action, "window_id": window_id() }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Get captured IPC traffic.
pub async fn ipc_captured(
    client: &ConnectorClient,
    filter: Option<&str>,
    pattern: Option<String>,
    since: Option<u64>,
    limit: usize,
    run: &RunArgs,
) -> Result<(), String> {
    if run.previous {
        let pattern = pattern.or(filter.map(containing));
        return print_report(previous_calls(client, pattern, since, limit).await);
    }
    let options = [
        ("filter", json!(filter)),
        ("pattern", json!(pattern)),
        ("since", json!(since)),
    ];
    let command = with(
        json!({ "type": "ipc_get_captured", "limit": limit }),
        options,
    );
    let command = since_mark(client, command, run).await?;
    print_report(client.send(command).await)
}

/// Emit a custom Tauri event.
pub async fn ipc_emit(
    client: &ConnectorClient,
    event_name: &str,
    payload_json: Option<&str>,
) -> Result<(), String> {
    let payload: Option<Value> = payload_json
        .map(|s| serde_json::from_str(s).map_err(|e| format!("Invalid JSON payload: {e}")))
        .transpose()?;

    let mut cmd = json!({
        "type": "ipc_emit_event",
        "event_name": event_name,
    });
    if let Some(p) = payload {
        cmd["payload"] = p;
    }
    let result = client.send(cmd).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Start or stop recording Tauri events: those of the whole app, or of one
/// window when it is named.
pub async fn event_listen(
    client: &ConnectorClient,
    action: &str,
    events: &[String],
    window: Option<&str>,
) -> Result<(), String> {
    if window.is_some() {
        require_newer_plugin(client, "events with --window-id").await?;
    }
    let command = json!({ "type": "ipc_listen", "action": action });
    let names = (!events.is_empty()).then_some(events);
    let options = [("events", json!(names)), ("window_id", json!(window))];
    print_json_result(client.send(with(command, options)).await)
}

/// Get captured events.
pub async fn event_captured(
    client: &ConnectorClient,
    pattern: Option<&str>,
    since: Option<u64>,
    limit: usize,
    run: &RunArgs,
) -> Result<(), String> {
    let options = [("pattern", json!(pattern)), ("since", json!(since))];
    if run.previous {
        return print_report(previous_log(client, "events", limit, options).await);
    }
    let command = with(
        json!({ "type": "event_get_captured", "limit": limit }),
        options,
    );
    let command = since_mark(client, command, run).await?;
    print_report(client.send(command).await)
}

/// Clear logs, IPC traffic, events, runtime entries, or all.
pub async fn clear_logs(client: &ConnectorClient, target: &str) -> Result<(), String> {
    let source = if target == "logs" { "console" } else { target };
    let command = json!({ "type": "clear_logs", "source": source });
    print_report(client.send(command).await)
}

/// Get captured frontend runtime events.
pub async fn runtime(client: &ConnectorClient, args: &RuntimeArgs) -> Result<(), String> {
    let kind = comma_list(&args.kind);
    let shared = [
        ("window_id", json!(window_id())),
        ("level", json!(comma_list(&args.level))),
        ("since", json!(args.since)),
    ];
    if args.run.previous {
        // Log files are not read by kind, so match the field in the line.
        let of_kind = kind.map(|kind| format!("\"kind\":\"(?:{})\"", kind.replace(',', "|")));
        let pattern = match (&args.pattern, of_kind) {
            (Some(_), Some(_)) => {
                return Err(
                    "invalid_arguments: --previous takes --kind or --pattern, not both".into(),
                )
            }
            (pattern, of_kind) => pattern.clone().or(of_kind),
        };
        let [window, level, since] = shared;
        let options = [window, level, since, ("pattern", json!(pattern))];
        return print_report(previous_log(client, "runtime", args.lines, options).await);
    }
    let command = with(
        json!({ "type": "runtime_get_captured", "limit": args.lines }),
        shared,
    );
    let options = [
        ("kind", json!(kind)),
        ("pattern", json!(args.pattern)),
        ("since_mark", json!(args.run.since_mark)),
    ];
    let result = client.send(with(command, options)).await?;
    check_mark(args.run.since_mark.as_deref(), &[("runtime", &result)]);
    print_report(Ok(result))
}

pub async fn artifacts_list(
    client: &ConnectorClient,
    kind: Option<&str>,
    limit: usize,
) -> Result<(), String> {
    let mut cmd = json!({ "type": "artifact_list", "limit": limit });
    if let Some(kind) = kind {
        cmd["kind"] = json!(kind);
    }
    print_json_result(client.send(cmd).await)
}

pub async fn artifact_prune(
    client: &ConnectorClient,
    keep: usize,
    kind: Option<&str>,
    delete_files: bool,
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "artifact_prune",
        "keep": keep,
        "delete_files": delete_files,
    });
    if let Some(kind) = kind {
        cmd["kind"] = json!(kind);
    }
    print_json_result(client.send(cmd).await)
}

pub async fn artifact_compare(
    client: &ConnectorClient,
    before: &str,
    after: &str,
    threshold: f64,
) -> Result<(), String> {
    let args = json!({"baselineId":before,"currentId":after});
    let report = if connector_client::inspection::protected_artifact_request(
        "artifact_compare",
        &args,
    ) {
        if threshold != 0.0 {
            return Err("invalid_arguments: protected comparison reports contract compatibility and byte equality; nonzero threshold is unsupported".into());
        }
        client.inspect("artifact_compare", &args).await?
    } else {
        let command = json!({
            "type": "artifact_compare",
            "before": artifact_name(before),
            "after": artifact_name(after),
            "threshold": threshold,
        });
        client.send(command).await?
    };
    // Protected captures report `equal`, and null when nothing can be said.
    let passed = report["passed"].as_bool().or(report["equal"].as_bool());
    print_json_result(Ok(report))?;
    match passed {
        Some(true) => Ok(()),
        Some(false) => Err("the artifacts differ more than allowed".into()),
        None => Err("the artifacts could not be compared".into()),
    }
}

/// Take the table of refs out of a DOM snapshot and store it. Only plugins up
/// to 0.17.12 send one here. They have numbered the whole page anew, so the
/// stored refs no longer fit the numbers that are about to be printed.
fn store_new_refs(
    dom: Option<&mut Value>,
    save: impl FnOnce(SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    let Some(dom) = dom.filter(|dom| dom["refs"].is_object()) else {
        return Ok(());
    };
    let refs = renumbered(dom);
    if let Some(dom) = dom.as_object_mut() {
        dom.remove("refs");
        dom.remove("allRefs");
    }
    save(refs)
}

/// The refs in the text of a snapshot by such a plugin, in place of all stored
/// ones. Those of other rows are left out: a number that was shown before may
/// mean another element there, and nobody has seen that.
fn renumbered(dom: &Value) -> SnapshotRefs {
    let refs = ref_table(&dom["refs"]);
    let meta = &dom["meta"];
    // They are in subtree files or, if these could not be written, in `subtrees`.
    // Whoever reads them there must not reach what a number meant before.
    let has_other_rows = meta["allRefsPath"].is_string() || meta["splitFailed"] == json!(true);
    SnapshotRefs {
        replaces_stored: !refs.is_empty() || has_other_rows,
        refs,
        snapshot_id: meta["snapshotId"].as_str().map(str::to_string),
        snapshot_mode: "ai".to_string(),
    }
}

pub async fn debug_mark(client: &ConnectorClient, label: Option<&str>) -> Result<(), String> {
    let mut cmd = json!({ "type": "debug_mark" });
    if let Some(label) = label {
        cmd["label"] = json!(label);
    }
    print_json_result(client.send(cmd).await)
}

#[allow(clippy::too_many_arguments)]
pub async fn debug_snapshot(
    client: &ConnectorClient,
    window_id: &str,
    include_dom: bool,
    include_screenshot: bool,
    include_logs: bool,
    include_ipc: bool,
    include_events: bool,
    include_runtime: bool,
    since: Option<u64>,
    since_mark: Option<&str>,
    max_tokens: Option<u64>,
    screenshot_name_hint: Option<&str>,
    save: impl FnOnce(SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "debug_snapshot",
        "window_id": window_id,
        "include_dom": include_dom,
        "include_screenshot": include_screenshot,
        "include_logs": include_logs,
        "include_ipc": include_ipc,
        "include_events": include_events,
        "include_runtime": include_runtime,
    });
    if let Some(since) = since {
        cmd["since"] = json!(since);
    }
    if let Some(since_mark) = since_mark {
        cmd["since_mark"] = json!(since_mark);
    }
    if let Some(max_tokens) = max_tokens {
        cmd["max_tokens"] = json!(max_tokens);
    }
    if let Some(name_hint) = screenshot_name_hint {
        cmd["screenshot_name_hint"] = json!(name_hint);
    }
    let mut result = client.send(cmd).await?;
    drop_image(result.get_mut("screenshot"));
    let logs = ["logs", "ipc", "events", "runtime"].map(|log| (log, &result[log]));
    check_mark(since_mark, &logs);
    print_gaps(&result);
    let saved = store_new_refs(result.get_mut("dom"), save);
    print_json_result(Ok(result))?;
    saved
}

/// Say what is missing from a debug snapshot. The command worked, so nobody
/// looks for an error inside its report.
fn print_gaps(snapshot: &Value) {
    for name in ["dom", "screenshot", "logs", "ipc", "events", "runtime"] {
        let part = &snapshot[name];
        print_warnings(part);
        if let Some(error) = part["error"].as_str() {
            eprintln!("warning: no {name}: {error}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn act_and_verify(
    client: &ConnectorClient,
    refs: &RefMap,
    action: &str,
    selector: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
    target_selector: Option<&str>,
    wait_for_selector: Option<&str>,
    wait_for_text: Option<&str>,
    timeout: u64,
    verify_dom: bool,
    verify_screenshot: bool,
    include_logs: bool,
    include_ipc: bool,
    include_runtime: bool,
    window_id: &str,
    save: impl FnOnce(SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    if ["check", "uncheck", "scroll-into-view"].contains(&action) {
        require_newer_plugin(client, &format!("act {action}")).await?;
    }
    let mut cmd = json!({
        "type": "webview_act_and_verify",
        "action": action,
        "timeout": timeout,
        "verify_dom": verify_dom,
        "verify_screenshot": verify_screenshot,
        "include_logs": include_logs,
        "include_ipc": include_ipc,
        "include_runtime": include_runtime,
        "window_id": window_id,
    });
    if let Some(selector) = selector {
        cmd["selector"] = json!(selector);
    }
    if let Some(text) = text {
        cmd["text"] = json!(text);
    }
    if let Some(key) = key {
        cmd["key"] = json!(key);
    }
    if let Some(target_selector) = target_selector {
        cmd["target_selector"] = json!(target_selector);
    }
    if let Some(wait_for_selector) = wait_for_selector {
        require_same_ref(client, refs, wait_for_selector).await?;
        cmd["wait_for_selector"] = json!(wait_for_selector);
    }
    if let Some(wait_for_text) = wait_for_text {
        cmd["wait_for_text"] = json!(wait_for_text);
    }
    let (mut report, failed) = match target_command(client, refs, cmd).await {
        Ok(report) => (report, false),
        Err(error) => {
            // A failed action carries what it collected inside its error.
            let error = String::from(error);
            let report: Value = serde_json::from_str(&error).unwrap_or_default();
            if !report["outcome"]["data"].is_object() {
                return Err(error);
            }
            (report, true)
        }
    };
    let evidence = match failed {
        true => &mut report["outcome"]["data"],
        false => &mut report,
    };
    drop_evidence_image(evidence);
    print_gaps(evidence);
    print_gaps(&evidence["snapshot"]);
    let saved = store_new_refs(evidence.pointer_mut("/snapshot/dom"), save);
    if failed {
        if let Err(error) = saved {
            eprintln!("Error: {error}");
        }
        return Err(report.to_string());
    }
    print_json_result(Ok(report))?;
    saved
}

fn drop_evidence_image(evidence: &mut Value) {
    // Plugins up to 0.17.12 put it into the snapshot.
    for place in ["/screenshot", "/snapshot/screenshot"] {
        drop_image(evidence.pointer_mut(place));
    }
}

/// Forward workflow lifecycle requests to the application-owned service.
pub async fn workflow(
    client: &ConnectorClient,
    host: &str,
    port: u16,
    command: crate::args::WorkflowCommand,
    selected_window: &str,
    app_instance_id: Option<&str>,
) -> Result<i32, String> {
    let (operation, args) = match command {
        crate::args::WorkflowCommand::Run { spec, wait_ms } => {
            let text = read_batch_spec_input(&spec)?;
            let mut spec: Value = serde_json::from_str(&text)
                .map_err(|error| format!("Invalid workflow JSON: {error}"))?;
            // As in a batch. The app would take `main`.
            if selected_window != "main" {
                if let Some(spec) = spec.as_object_mut() {
                    spec.entry("windowId")
                        .or_insert_with(|| json!(selected_window));
                }
            }
            ("workflow_run", json!({ "spec": spec, "waitMs": wait_ms }))
        }
        crate::args::WorkflowCommand::Get {
            run_id,
            cursor,
            include,
            evidence_id,
            offset,
        } => {
            let mut args = json!({ "runId": run_id });
            if let Some(cursor) = cursor {
                args["cursor"] = json!(cursor);
            }
            if !include.is_empty() {
                args["include"] = json!(include.concat());
            }
            if let Some(evidence_id) = evidence_id {
                args["evidenceId"] = json!(evidence_id);
            }
            if let Some(offset) = offset {
                args["offset"] = json!(offset);
            }
            ("workflow_get", args)
        }
        crate::args::WorkflowCommand::Cancel { run_id } => {
            ("workflow_cancel", json!({"runId":run_id}))
        }
        crate::args::WorkflowCommand::Resume {
            run_id,
            expected_revision,
            checkpoint_id,
            intent,
        } => (
            "workflow_resume",
            json!({"runId":run_id,"expectedRevision":expected_revision,"checkpointId":checkpoint_id,"intent":intent}),
        ),
        crate::args::WorkflowCommand::Capabilities => {
            ("workflow_capabilities", json!({"windowId":selected_window}))
        }
    };
    let report =
        connector_mcp_server::tools::dispatch_tool(client, host, port, operation, &args).await?;
    // A run read back from the journal belongs to an earlier process, which
    // is the one its handle stays bound to.
    let ran_here = report["recoveredFromJournal"] != json!(true);
    if let (Some(run_id), Some(instance), true) = (
        report.get("runId").and_then(Value::as_str),
        app_instance_id,
        ran_here,
    ) {
        if let Err(error) = crate::identity_binding::save(
            run_id,
            &crate::identity_binding::Binding {
                app_instance_id: instance.into(),
                host: host.into(),
                port,
            },
        ) {
            eprintln!("Warning: could not retain instance binding: {error}; recover with --app-instance-id {instance}");
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
    );
    Ok(if operation == "workflow_capabilities" {
        0
    } else {
        connector_mcp_server::tools::workflow_result_exit_code(&report)
    })
}

/// Run a JSON batch of MCP tool actions through the shared batch executor,
/// dispatching each action via the standalone MCP server's tool table so the
/// CLI speaks the exact same vocabulary as both MCP servers.
#[allow(clippy::too_many_arguments)]
pub async fn batch(
    client: &ConnectorClient,
    host: &str,
    port: u16,
    spec_input: &str,
    save: Option<&Path>,
    mode: Option<&str>,
    continue_on_error: bool,
    max_parallel: Option<usize>,
    window_id: &str,
    refs: &RefMap,
    save_refs: impl Fn(&str, SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    let text = read_batch_spec_input(spec_input)?;
    let value = prepare_batch_spec_value(
        &text,
        mode,
        continue_on_error,
        max_parallel,
        save,
        window_id,
    )?;

    let run = |tool: String, mut targs: Value| async move {
        if tool.starts_with("workflow_") {
            return Err("workflow lifecycle operations cannot be nested in batch_actions".into());
        }
        resolve_refs(client, refs, &tool, &mut targs).await?;
        let dispatched =
            connector_mcp_server::tools::dispatch_tool(client, host, port, &tool, &targs);
        let mut result = dispatched.await?;
        if tool == "webview_screenshot" {
            let window = window_of(&targs).unwrap_or(window_id);
            let labels = label_refs(client, window, &result).await;
            if !labels.is_empty() {
                result["refs"] = json!(labels);
            }
        }
        Ok(result)
    };
    let mut report = connector_client::batch::run_from_value(&value, run).await?;
    // A number means the element that it was shown for last.
    let mut saved = Ok(());
    let mut logs: Vec<_> = report.logs.iter().collect();
    logs.sort_by_key(|log| log.started_at_ms);
    for log in logs {
        let args = &value["actions"][log.index]["args"];
        let window = window_of(args).unwrap_or(window_id);
        saved = saved.and(save_refs(window, refs_in(log, args)));
    }
    for log in &mut report.logs {
        let outcome = log.outcome.as_mut().map(|outcome| &mut outcome.data);
        for data in log.result.iter_mut().chain(outcome) {
            drop_unprinted(&log.tool, data);
        }
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    if report.ok {
        return saved;
    }
    if let Err(error) = saved {
        eprintln!("Error: {error}");
    }
    Err(format!(
        "batch finished with {} failed and {} skipped action(s)",
        report.failed, report.skipped
    ))
}

/// The window that the arguments of a batch action name.
fn window_of(args: &Value) -> Option<&str> {
    args["windowId"].as_str().or(args["window_id"].as_str())
}

/// Make the refs in the arguments of a batch action mean the elements that they
/// were shown for, as in the command for this tool. Only plugins up to 0.17.12
/// need that: they may have given the numbers to other elements since.
async fn resolve_refs(
    client: &ConnectorClient,
    refs: &RefMap,
    tool: &str,
    args: &mut Value,
) -> Result<(), String> {
    // These take no refs, and `e5` may be a text to look for.
    if matches!(tool, "webview_find_element" | "webview_dom_snapshot") {
        return Ok(());
    }
    for field in [
        "selector",
        "targetSelector",
        "target_selector",
        "waitForSelector",
        "wait_for_selector",
    ] {
        let target = args[field].as_str().unwrap_or_default().to_string();
        if parse_ref(&target).is_none() {
            continue;
        }
        if older_plugin(client).await?.is_none() {
            return Ok(());
        }
        // `refs` are those of the window that the whole command is for.
        if let Some(window) = window_of(args).filter(|window| *window != window_id()) {
            let what =
                format!("{target} of window {window} in a batch without --window-id {window}");
            return require_newer_plugin(client, &what).await;
        }
        if tool == "webview_wait_for" || field.starts_with("wait") {
            require_same_ref(client, refs, &target).await?;
        } else {
            args[field] = json!(selector_of_ref(client, refs, &target).await?);
        }
    }
    Ok(())
}

/// The refs that the log of a batch action shows. The next command has to find
/// the same elements by them.
fn refs_in(log: &ActionLog, args: &Value) -> SnapshotRefs {
    let outcome = log.outcome.as_ref();
    let data = outcome.map_or(&Value::Null, |outcome| &outcome.data);
    let mode = args["mode"].as_str().or(args["type"].as_str());
    let snapshot = match &*log.tool {
        // The other modes assign no refs.
        "webview_dom_snapshot" if mode.is_none_or(|mode| mode == "ai") => data,
        "debug_snapshot" => &data["dom"],
        "webview_act_and_verify" => &data["snapshot"]["dom"],
        _ => &Value::Null,
    };
    if snapshot["refs"].is_object() && is_older_plugin(&snapshot["meta"]) {
        return renumbered(snapshot);
    }
    let refs = match &*log.tool {
        "webview_find_element" | "get_cached_dom" | "webview_screenshot" => snapshot_refs(data),
        // Plugins up to 0.17.12 send no `truncated`. They may count anew for a
        // search and do not say which elements they mean.
        "webview_search_snapshot" if data["truncated"].is_null() => {
            refs_in_text(&data["matches"].to_string())
                .map(|id| (id.to_string(), RefEntry::unknown()))
                .collect()
        }
        _ => snapshot_refs(snapshot),
    };
    SnapshotRefs {
        refs,
        snapshot_id: None,
        snapshot_mode: "ai".to_string(),
        replaces_stored: false,
    }
}

/// Leave out what the command for this tool leaves out as well. A screenshot
/// is saved, unless its action asks for the image itself.
fn drop_unprinted(tool: &str, data: &mut Value) {
    match tool {
        "debug_snapshot" | "webview_act_and_verify" => drop_evidence_image(data),
        // Without a file, the image is all there is.
        "artifact_read" if data["path"].is_string() || data["artifact"]["path"].is_string() => {
            drop_image(Some(data))
        }
        "webview_screenshot" => {
            // What its labels mean is stored by now.
            data.as_object_mut().and_then(|data| data.remove("refs"));
        }
        _ => {}
    }
}

/// Resolve the batch spec argument: '-' reads stdin, inline JSON is used
/// verbatim, anything else is treated as a file path.
fn read_batch_spec_input(spec: &str) -> Result<String, String> {
    let trimmed = spec.trim();
    if trimmed == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| format!("Failed to read batch spec from stdin: {e}"))?;
        return Ok(buf);
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(trimmed.to_string());
    }
    std::fs::read_to_string(trimmed)
        .map_err(|e| format!("Failed to read batch spec file '{trimmed}': {e}"))
}

/// Parse the spec text and apply CLI overrides (mode, stopOnError,
/// maxParallel, save) plus the CLI-wide --window-id as the default windowId
/// for actions that don't set one themselves.
fn prepare_batch_spec_value(
    text: &str,
    mode: Option<&str>,
    continue_on_error: bool,
    max_parallel: Option<usize>,
    save: Option<&Path>,
    window_id: &str,
) -> Result<Value, String> {
    let mut value: Value =
        serde_json::from_str(text).map_err(|e| format!("Invalid batch spec JSON: {e}"))?;

    // Bare-array shorthand: wrap so overrides below have an object to land on.
    if value.is_array() {
        value = json!({ "actions": value });
    }
    if !value.is_object() {
        return Err("batch spec must be a JSON object or array".to_string());
    }
    if let Some(mode) = mode {
        if mode != "sequential" && mode != "parallel" {
            return Err(format!(
                "--mode must be 'sequential' or 'parallel', got '{mode}'"
            ));
        }
        value["mode"] = json!(mode);
    }
    if continue_on_error {
        value["stopOnError"] = json!(false);
    }
    if let Some(max) = max_parallel {
        value["maxParallel"] = json!(max);
    }
    if let Some(path) = save {
        value["save"] = json!(path.to_string_lossy());
    }
    if window_id != "main" {
        if let Some(actions) = value.get_mut("actions").and_then(|v| v.as_array_mut()) {
            for action in actions.iter_mut() {
                // A tool without a window argument would reject the extra one.
                let takes_window = action["tool"]
                    .as_str()
                    .is_some_and(|tool| connector_client::tool_command::accepts(tool, "windowId"));
                let Some(action_obj) = action.as_object_mut().filter(|_| takes_window) else {
                    continue;
                };
                let args = action_obj.entry("args").or_insert_with(|| json!({}));
                if args.is_null() {
                    *args = json!({});
                }
                if let Some(obj) = args.as_object_mut() {
                    if !obj.contains_key("window_id") {
                        obj.entry("windowId").or_insert_with(|| json!(window_id));
                    }
                }
            }
        }
    }
    Ok(value)
}

/// Show running commands and quarantines, or release a quarantine.
pub async fn resources(
    client: &ConnectorClient,
    action: &str,
    request_id: Option<&str>,
    all: bool,
) -> Result<(), String> {
    let mut command = json!({ "type": "resources", "action": action });
    if let Some(request_id) = request_id {
        command["request_id"] = json!(request_id);
    }
    if all {
        command["all"] = json!(true);
    }
    let result = client.send(command).await?;
    print!("{}", format_resources(&result));
    Ok(())
}

fn format_resources(result: &Value) -> String {
    let mut out = String::new();
    if let Some(released) = result["released"].as_array() {
        if released.is_empty() {
            out.push_str("Nothing released\n");
        }
        for entry in released {
            out.push_str(&format!(
                "released {} ({})\n",
                entry["requestId"]
                    .as_str()
                    .or(entry["id"].as_str())
                    .unwrap_or("?"),
                entry["reason"].as_str().unwrap_or("unknown")
            ));
        }
    }
    let scopes = |entry: &Value| -> String {
        let scopes = entry["resources"].as_array().into_iter().flatten();
        let scopes: Vec<&str> = scopes.filter_map(Value::as_str).collect();
        scopes.join(", ")
    };
    // What runs right now; plugins up to 0.17.12 do not say.
    for entry in result["active"].as_array().into_iter().flatten() {
        let started = entry["sinceMs"].as_u64().unwrap_or_else(now_ms);
        let mut state = format!("{}s", now_ms().saturating_sub(started) / 1000);
        for flag in ["shared", "waiting"] {
            if entry[flag] == json!(true) {
                state.push_str(&format!(", {flag}"));
            }
        }
        out.push_str(&format!(
            "active {} ({state}) scopes: {}\n",
            entry["holder"].as_str().unwrap_or("?"),
            scopes(entry)
        ));
    }
    let quarantined = result["quarantined"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if quarantined.is_empty() {
        out.push_str("No quarantined resources\n");
    }
    for entry in &quarantined {
        // 0.17.8+ plugins report when the quarantine expires on its own.
        let expires = entry["expiresInMs"]
            .as_u64()
            .map(|ms| format!(", expires in {}s", ms.div_ceil(1000)))
            .unwrap_or_default();
        let holder = entry["holder"]
            .as_str()
            .map(|holder| format!(" by {holder}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "quarantined {} ({}{holder}) scopes: {}{expires}\n",
            entry["requestId"]
                .as_str()
                .or(entry["id"].as_str())
                .unwrap_or("?"),
            entry["reason"].as_str().unwrap_or("unknown"),
            scopes(entry)
        ));
    }
    // Identical lines (older plugins record one per settlement) print once
    // with a count, in first-seen order.
    let mut late_lines: Vec<(String, usize)> = Vec::new();
    for entry in result["lateSettlements"].as_array().into_iter().flatten() {
        let line = format!(
            "late result {}: {}{}",
            entry["requestId"].as_str().unwrap_or("?"),
            entry["outcome"].as_str().unwrap_or("?"),
            if entry["releasedQuarantine"].as_bool() == Some(true) {
                " (released quarantine)"
            } else {
                ""
            }
        );
        match late_lines.iter_mut().find(|(seen, _)| *seen == line) {
            Some((_, count)) => *count += 1,
            None => late_lines.push((line, 1)),
        }
    }
    for (line, count) in late_lines {
        if count > 1 {
            out.push_str(&format!("{line} (x{count})\n"));
        } else {
            out.push_str(&format!("{line}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_that_never_answered_gets_a_hint_and_a_lost_connection_does_not() {
        use connector_client::outcome::{ExecutionOutcome, WorkflowError};
        let silent = |dispatch: Value| {
            let error = WorkflowError::new("outcome_unknown", "executing", "no answer");
            let mut outcome = ExecutionOutcome::unknown(error);
            outcome.dispatch = dispatch;
            json!({"error": "no answer", "outcome": outcome}).to_string()
        };
        let hinted = page_silent_hint(silent(json!({"requestId": "r", "dispatched": true})));
        assert!(hinted.contains("windows focus") && hinted.contains("--bring-to-front"));
        for other in [
            silent(json!({})),
            "outcome_unknown: Connection closed (requestId: r); remote execution may continue"
                .into(),
            "boom".into(),
        ] {
            assert_eq!(page_silent_hint(other.clone()), other);
        }
    }

    #[test]
    fn an_app_that_cannot_focus_windows_is_named_as_too_old() {
        let old = "Invalid request: unknown variant `window_focus`, expected one of `ping`";
        assert!(window_focus_error(old.into()).contains("0.17.4"));
        let refused = "invalid_arguments: Window 'x' not found";
        assert_eq!(window_focus_error(refused.into()), refused);
    }

    #[test]
    fn a_text_filter_becomes_a_pattern_that_matches_only_that_text() {
        assert_eq!(containing("Save"), "(?i)Save");
        assert_eq!(containing("a.b(c) é\\"), "(?i)a\\.b\\(c\\) é\\\\");
        assert_eq!(containing("<b>"), "(?i)<b>");
    }

    #[test]
    fn running_commands_are_listed_with_what_they_hold() {
        let text = format_resources(&json!({
            "active": [
                {"holder": "ipc_execute_command", "resources": ["backend"], "sinceMs": now_ms() - 7_400},
                {"holder": "webview_screenshot", "resources": ["ui/window/main"], "sinceMs": now_ms(), "shared": true},
            ],
            "quarantined": [],
        }));
        assert!(
            text.contains("active ipc_execute_command (7s) scopes: backend\n"),
            "{text}"
        );
        assert!(
            text.contains("active webview_screenshot (0s, shared) scopes: ui/window/main\n"),
            "{text}"
        );
    }

    #[test]
    fn repeated_late_results_print_once_with_a_count() {
        let entry = json!({"requestId": "req-7", "outcome": "lost", "releasedQuarantine": false});
        let text = format_resources(&json!({
            "quarantined": [],
            "lateSettlements": [entry.clone(), entry.clone(), entry,
                {"requestId": "req-8", "outcome": "lost", "releasedQuarantine": false}]
        }));
        assert_eq!(text.matches("late result req-7").count(), 1, "{text}");
        assert!(text.contains("late result req-7: lost (x3)\n"), "{text}");
        assert!(text.contains("late result req-8: lost\n"), "{text}");
    }

    #[test]
    fn resources_output_shows_when_a_quarantine_expires() {
        let text = format_resources(&json!({
            "quarantined": [{"id": "q3", "requestId": "req-3", "reason": "outcome_unknown",
                "resources": ["backend"], "expiresInMs": 41_200}],
            "quarantineTtlMs": 60_000
        }));
        assert!(
            text.contains("quarantined req-3 (outcome_unknown) scopes: backend, expires in 42s"),
            "{text}"
        );
    }

    #[test]
    fn resources_output_names_request_ids_and_reasons() {
        let text = format_resources(&json!({
            "released": [{"id": "q1", "requestId": "req-1", "reason": "outcome_unknown"}],
            "quarantined": [{"id": "q2", "requestId": null, "reason": "interrupted", "resources": ["backend", "ui"]}],
            "lateSettlements": [{"requestId": "req-0", "outcome": "succeeded", "releasedQuarantine": true}]
        }));
        assert!(text.contains("released req-1 (outcome_unknown)"), "{text}");
        assert!(
            text.contains("quarantined q2 (interrupted) scopes: backend, ui"),
            "{text}"
        );
        assert!(
            text.contains("late result req-0: succeeded (released quarantine)"),
            "{text}"
        );
    }

    #[test]
    fn log_times_are_local_with_an_offset_label() {
        let winnipeg = chrono::FixedOffset::west_opt(5 * 3600).unwrap();
        // 2026-10-27T16:18:05.250Z
        let ms = 1_793_117_885_250;
        assert_eq!(format_log_time(ms, &winnipeg), "11:18:05.250 -05:00");
        assert_eq!(format_log_time(ms, &chrono::Utc), "16:18:05.250 +00:00");
    }

    #[test]
    fn batch_spec_inline_json_is_used_verbatim() {
        assert_eq!(
            read_batch_spec_input(r#"{"actions":[]}"#).unwrap(),
            r#"{"actions":[]}"#
        );
        assert_eq!(
            read_batch_spec_input(r#"[{"tool":"x"}]"#).unwrap(),
            r#"[{"tool":"x"}]"#
        );
        assert!(read_batch_spec_input("/no/such/spec-file.json").is_err());
    }

    #[test]
    fn batch_spec_overrides_apply() {
        let value = prepare_batch_spec_value(
            r#"{ "actions": [ { "tool": "bridge_status" } ] }"#,
            Some("parallel"),
            true,
            Some(3),
            Some(std::path::Path::new("/tmp/report.json")),
            "main",
        )
        .unwrap();
        assert_eq!(value["mode"], json!("parallel"));
        assert_eq!(value["stopOnError"], json!(false));
        assert_eq!(value["maxParallel"], json!(3));
        assert_eq!(value["save"], json!("/tmp/report.json"));
    }

    #[test]
    fn batch_spec_wraps_bare_array_and_injects_window_id() {
        let value = prepare_batch_spec_value(
            r##"[
                { "tool": "webview_dom_snapshot" },
                { "tool": "webview_interact", "args": { "windowId": "other" } },
                { "tool": "webview_interact", "args": { "window_id": "other" } },
                { "tool": "bridge_status" },
                { "tool": "ipc_get_captured", "args": { "limit": 5 } }
            ]"##,
            None,
            false,
            None,
            None,
            "settings",
        )
        .unwrap();
        let args: Vec<&Value> = (0..5).map(|i| &value["actions"][i]["args"]).collect();
        // Missing windowId gets the CLI-wide default; explicit ones are kept,
        // and a tool that knows no window is left alone.
        assert_eq!(args[0], &json!({"windowId": "settings"}));
        assert_eq!(args[1], &json!({"windowId": "other"}));
        assert_eq!(args[2], &json!({"window_id": "other"}));
        assert_eq!(args[3], &Value::Null);
        assert_eq!(args[4], &json!({"limit": 5}));
    }

    #[test]
    fn batch_spec_rejects_bad_mode_and_non_object() {
        assert!(prepare_batch_spec_value(
            r#"{ "actions": [] }"#,
            Some("sideways"),
            false,
            None,
            None,
            "main"
        )
        .is_err());
        assert!(prepare_batch_spec_value("42", None, false, None, None, "main").is_err());
    }
}
