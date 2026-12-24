//! Tauri IPC: invoke, monitoring, captured calls and frontend events.

use super::*;
use crate::state::LogSource;
use std::cell::RefCell;
use std::collections::HashSet;

/// How long to wait for a command that the caller sets no limit for.
const COMMAND_TIMEOUT_MS: u64 = 15_000;
const MAX_COMMAND_TIMEOUT_MS: u64 = 600_000;

pub async fn ipc_execute_command(
    id: &str,
    command: &str,
    args: Option<&serde_json::Value>,
    window_id: &str,
    timeout_ms: Option<u64>,
    bridge: &Bridge,
) -> Response {
    if command.trim().is_empty() {
        return invalid_arguments(id, "command needs the name of a Tauri command");
    }
    let timeout_ms = timeout_ms.unwrap_or(COMMAND_TIMEOUT_MS);
    if !(1..=MAX_COMMAND_TIMEOUT_MS).contains(&timeout_ms) {
        return invalid_arguments(
            id,
            format!("timeoutMs must be between 1 and {MAX_COMMAND_TIMEOUT_MS}"),
        );
    }
    // The script hands over the command's error itself: from a rejection the
    // page would pass on a message only, and many errors are plain objects.
    // Binary data has no JSON.
    let script = format!(
        r#"(async () => {{
            const tauri = window.__TAURI_INTERNALS__ || (window.__TAURI__ && window.__TAURI__.core);
            if (!tauri) throw new Error("Tauri IPC not available");
            try {{
                const value = await tauri.invoke({command}, {args});
                const binary = value instanceof ArrayBuffer || ArrayBuffer.isView(value);
                return {{ ok: true, value: binary ? {{ type: "binary", byteLength: value.byteLength }} : value }};
            }} catch (error) {{
                return {{ ok: false, error: error instanceof Error ? error.message : error }};
            }}
        }})()"#,
        command = js_string(command),
        args = args.map_or_else(|| "{}".to_string(), |args| args.to_string()),
    );
    let reply = bridge
        .execute_js_for_window_typed(&script, timeout_ms, window_id)
        .await;
    let outcome = match reply {
        Ok(reply) if reply["ok"] == false => command_failure(command, &reply["error"]),
        Ok(mut reply) => {
            let value = reply.get_mut("value").map(serde_json::Value::take);
            return Response::success(id.to_string(), value.unwrap_or_default());
        }
        Err(error) => {
            let timed_out = matches!(&error, BridgeError::DispatchedOutcomeUnknown { reason, .. }
                if reason.contains("timeout"));
            let mut outcome = bridge_error_outcome(error);
            if let Some(error) = outcome.error.as_mut().filter(|_| timed_out) {
                error.message = format!(
                    "{command} did not return within {timeout_ms} ms and may still be running; pass a larger timeoutMs for a slow command ({})",
                    error.message
                );
            }
            outcome
        }
    };
    Response::outcome_error(id.to_string(), outcome)
}

/// Why `invoke` rejected. Tauri itself answers before it calls the command
/// when it denies it or cannot read its arguments; any other error is the
/// command's own, which may have done something before it gave up.
fn command_failure(command: &str, error: &serde_json::Value) -> ExecutionOutcome {
    let message = match error {
        serde_json::Value::String(message) => message.clone(),
        serde_json::Value::Null => format!("{command} returned an error without a message"),
        error => error.to_string(),
    };
    let (code, message, effect) = if ipc_denied_before_running(command, &message) {
        let message = format!(
            "{message}\n\nhint: grant the command in the app's capabilities (src-tauri/capabilities/*.json) for this window, or check the command name"
        );
        ("ipc_not_allowed", message, EffectStatus::None)
    } else if ipc_arguments_refused(command, &message) {
        ("invalid_arguments", message, EffectStatus::None)
    } else {
        ("execution_failed", message, EffectStatus::Possible)
    };
    let mut outcome =
        ExecutionOutcome::failed(WorkflowError::new(code, "executing", message), effect);
    outcome.dispatch = serde_json::json!({"dispatched": true});
    outcome
}

/// True when Tauri could not turn the arguments into what `command` takes.
fn ipc_arguments_refused(command: &str, error: &str) -> bool {
    // It names a plugin's command without the plugin.
    let name = command.rsplit('|').next().unwrap_or(command);
    error.starts_with("invalid args `") && error.contains(&format!("` for command `{name}`: "))
}

/// How Tauri's refusal goes on after the name of the command, in the words of
/// `RuntimeAuthority::resolve_access_message`. An app's own error can begin in
/// the same way, for a command that has already done something.
const REFUSED: &str = r#"(?: not allowed(?:\. (?:Permissions associated with this command: |Plugin not found|Command not found)| on window "[^"\n]*", webview "| on origin \[(?:local|remote: \S+)\]\. )| explicitly denied on origin (?:local|remote: \S+)\s+referenced by: )"#;

/// True when a script failed on Tauri's own refusal of an IPC call (ACL
/// denial, unknown plugin or command), whatever the command was. Tauri raises
/// these before any command code runs (R2 0.17.7: `minimize()` without
/// `core:window:allow-minimize` quarantined the backend and UI).
pub(super) fn tauri_acl_denial(error: &str) -> bool {
    static DENIAL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    DENIAL
        .get_or_init(|| {
            Regex::new(&format!(
                r"(?m)(?:^|[\s:])(?:[\w.:|-]+{REFUSED}|Command [\w.:|-]+ not (?:found|allowed by ACL)\s*$)"
            ))
            .expect("valid regex")
        })
        .is_match(error)
}

/// Outcome for a script stopped by a Tauri IPC refusal: the denied command
/// never ran, so nothing is quarantined.
pub(super) fn ipc_denied_outcome(request_id: &str, message: &str) -> ExecutionOutcome {
    let mut outcome = ExecutionOutcome::failed(
        WorkflowError::new(
            "ipc_not_allowed",
            "executing",
            format!(
                "{message}\n\nhint: Tauri refused the IPC call before the command ran; grant it in the app's capabilities (src-tauri/capabilities/*.json) for this window, or check the command name"
            ),
        ),
        EffectStatus::None,
    );
    outcome.dispatch = serde_json::json!({
        "requestId": request_id,
        "dispatched": true,
        "commandExecuted": false,
    });
    outcome.warnings.push(
        "The denied IPC command did not run, so nothing was quarantined; script statements before the denied call did run".into(),
    );
    outcome
}

/// True for Tauri's own refusals of `command` (ACL denial, unknown plugin or
/// command), which are raised before any command code runs.
fn ipc_denied_before_running(command: &str, error: &str) -> bool {
    static REFUSAL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let refusal = REFUSAL.get_or_init(|| Regex::new(&format!("^{REFUSED}")).expect("valid regex"));
    let error = error.trim_start_matches("Error: ").trim();
    let (plugin, name) = match command
        .strip_prefix("plugin:")
        .and_then(|c| c.split_once('|'))
    {
        Some((plugin, name)) => (Some(plugin), name),
        None => (None, command),
    };
    let pretty = plugin.map_or_else(|| name.to_string(), |plugin| format!("{plugin}.{name}"));
    let rest = error.strip_prefix(&pretty);
    rest.is_some_and(|rest| refusal.is_match(rest))
        || error == format!("Command {name} not found")
        // All that a release build says about a denial.
        || error == format!("Command {command} not allowed by ACL")
        || plugin.is_some_and(|plugin| error == format!("plugin {plugin} not found"))
}

pub async fn ipc_monitor(
    id: &str,
    action: &str,
    window_id: &str,
    state: &PluginState,
    bridge: &crate::bridge::Bridge,
) -> Response {
    let on = match action {
        "start" => true,
        "stop" => false,
        _ => {
            return invalid_arguments(id, format!("Unknown action: {action}. Use: start, stop"));
        }
    };
    let outcome = state
        .capture
        .set_monitor(window_id, on, state, bridge)
        .await;
    Response::with_outcome(id.to_string(), outcome)
}

pub async fn ipc_get_captured(
    id: &str,
    filter: Option<&str>,
    pattern: Option<&str>,
    limit: usize,
    since: Option<u64>,
    since_mark: Option<&str>,
    state: &PluginState,
) -> Response {
    let filter = match LogFilter::new(state, since, since_mark, None, pattern).await {
        Ok(query) => LogFilter {
            text: filter.map(str::to_lowercase),
            ..query
        },
        Err(message) => return invalid_arguments(id, message),
    };
    // An empty log must not hide that the pages stopped reporting their calls.
    state.capture.check_monitors().await;
    state.capture.flush_logs().await;
    // A call has a line for its start and one for its end. The lines come
    // newest first, and only the newest says how the call stands.
    let seen = RefCell::new(HashSet::new());
    let mut tail = state
        .read_log(LogSource::Ipc, limit, move |line| {
            let entry: serde_json::Value = serde_json::from_str(line).ok()?;
            let newest = entry["id"]
                .as_str()
                .is_none_or(|call| seen.borrow_mut().insert(call.to_owned()));
            newest.then(|| filter.keep(line)).flatten()
        })
        .await;
    tail.entries
        .sort_by_key(|entry| entry["timestamp"].as_u64());
    let mut result = tail_result("events", tail);
    result["monitors"] = state.capture.monitor_reports().into();
    Response::success(id.to_string(), result)
}

/// Tauri panics when it is asked to listen to a name it does not allow.
fn event_name_error(name: &str) -> Option<String> {
    (!crate::capture::is_event_name(name)).then(|| {
        format!(
            "{name:?} is not a Tauri event name: only letters, digits, '-', '/', ':' and '_' are allowed. There are no wildcards; name each event"
        )
    })
}

fn invalid_arguments(id: &str, message: impl Into<String>) -> Response {
    Response::not_dispatched(id.to_string(), "invalid_arguments", message)
}

pub async fn ipc_emit_event(
    id: &str,
    event_name: &str,
    payload: Option<&serde_json::Value>,
    app: Option<&tauri::AppHandle>,
) -> Response {
    if let Some(error) = event_name_error(event_name) {
        return invalid_arguments(id, error);
    }
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };

    let payload_value = payload.cloned().unwrap_or(serde_json::Value::Null);
    match app.emit(event_name, payload_value) {
        Ok(()) => Response::success(id.to_string(), serde_json::json!({ "emitted": event_name })),
        Err(e) => Response::error(id.to_string(), format!("Emit failed: {e}")),
    }
}

/// Start or stop recording Tauri events. Needs no page: the host listens.
pub async fn ipc_listen(
    id: &str,
    action: &str,
    events: Option<&[String]>,
    window_id: Option<&str>,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
    _bridge: &crate::bridge::Bridge,
) -> Response {
    let events = events.filter(|events| !events.is_empty());
    if let Some(error) = events
        .into_iter()
        .flatten()
        .find_map(|name| event_name_error(name))
    {
        return invalid_arguments(id, error);
    }
    let start = match (action, events) {
        ("start", Some(events)) => Some(events),
        ("start", None) => {
            return invalid_arguments(id, "start needs events: the names of the events to record");
        }
        ("stop", _) => None,
        _ => {
            return invalid_arguments(id, format!("Unknown action: {action}. Use: start, stop"));
        }
    };
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };
    let result = match start {
        Some(events) => state.capture.listen(app, events, window_id, state),
        None => Ok(state.capture.unlisten(app, events, window_id)),
    };
    match result {
        Ok(report) => Response::success(id.to_string(), report),
        Err(reason) => Response::outcome_error(
            id.to_string(),
            bridge_error_outcome(BridgeError::NotDispatched {
                request_id: id.to_string(),
                reason,
            }),
        ),
    }
}

pub async fn event_get_captured(
    id: &str,
    event: Option<&str>,
    pattern: Option<&str>,
    limit: usize,
    since: Option<u64>,
    since_mark: Option<&str>,
    state: &PluginState,
) -> Response {
    if let Some(error) = event.and_then(event_name_error) {
        return invalid_arguments(id, error);
    }
    let filter = match LogFilter::new(state, since, since_mark, None, pattern).await {
        Ok(filter) => filter,
        Err(message) => return invalid_arguments(id, message),
    };
    let event = event.map(str::to_owned);
    state.capture.flush_logs().await;
    let tail = state
        .read_log(LogSource::Events, limit, move |line| {
            filter
                .keep(line)
                .filter(|entry| event.as_ref().is_none_or(|name| entry["event"] == **name))
        })
        .await;
    let mut result = tail_result("entries", tail);
    result["listening"] = state.capture.listening().into();
    Response::success(id.to_string(), result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{run_native_harness, test_page_message, test_queued_bridge};
    use connector_client::outcome::ExecutionStatus;
    use serde_json::{Value, json};

    /// Calls `command` in a page whose `invoke` is this JavaScript function;
    /// `None` when node is unavailable.
    async fn call(command: &str, invoke: &str) -> Option<Response> {
        let (bridge, mut rx) = test_queued_bridge().await;
        let args = json!({"name": "it's"});
        // Node starts while the command waits.
        let limit = Some(60_000);
        let call = ipc_execute_command("c", command, Some(&args), "main", limit, &bridge);
        tokio::pin!(call);
        loop {
            let sent = tokio::select! {
                response = &mut call => return Some(response),
                sent = rx.recv() => serde_json::from_str::<Value>(&sent.unwrap()).unwrap(),
            };
            let script = sent["script"].as_str().unwrap();
            let mut reply = json!({"result": 1});
            if script.contains("tauri.invoke") {
                let page = format!(
                    "__CONNECTOR_RUN__('page', async function () {{ window.__TAURI_INTERNALS__ = {{ invoke: {invoke} }}; return {script}; }})"
                );
                reply =
                    run_native_harness(&json!([{"id": "page", "scripts": [page]}]))?["page"].take();
            }
            reply["id"] = sent["id"].clone();
            test_page_message(&bridge, reply).await;
        }
    }

    #[tokio::test]
    async fn a_command_gets_its_arguments_and_returns_its_value() {
        let Some(response) = call("save", "async (command, args) => ({ command, args })").await
        else {
            eprintln!("node unavailable; skipping");
            return;
        };
        let ResponsePayload::Success { result } = response.payload else {
            panic!("{:?}", response.payload);
        };
        assert_eq!(result, json!({"command": "save", "args": {"name": "it's"}}));
        let silent = call("save", "async () => undefined").await.unwrap();
        let null = json!({"id": "c", "result": null});
        let silent = serde_json::to_value(silent).unwrap();
        assert_eq!(silent["result"], null["result"], "{silent}");
        assert!(silent.get("error").is_none());
    }

    #[tokio::test]
    async fn binary_data_is_named_and_not_shown_as_an_empty_object() {
        for value in [
            "new ArrayBuffer(3)",
            "new Uint8Array(new ArrayBuffer(9), 1, 3)",
        ] {
            let Some(response) = call("read_file", &format!("async () => {value}")).await else {
                eprintln!("node unavailable; skipping");
                return;
            };
            let ResponsePayload::Success { result } = response.payload else {
                panic!("{:?}", response.payload);
            };
            assert_eq!(
                result,
                json!({"type": "binary", "byteLength": 3}),
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_command_says_whether_it_ran() {
        let missing =
            "invalid args `name` for command `save`: command save missing required key name";
        let (ran, did_not) = (EffectStatus::Possible, EffectStatus::None);
        for (command, thrown, code, effect, message) in [
            (
                "save",
                json!("disk full"),
                "execution_failed",
                ran,
                "disk full",
            ),
            (
                "save",
                json!({"code": "ENOSPC"}),
                "execution_failed",
                ran,
                r#"{"code":"ENOSPC"}"#,
            ),
            (
                "save",
                Value::Null,
                "execution_failed",
                ran,
                "save returned an error without a message",
            ),
            (
                "save",
                json!(missing),
                "invalid_arguments",
                did_not,
                missing,
            ),
            (
                "plugin:store|save",
                json!(missing),
                "invalid_arguments",
                did_not,
                missing,
            ),
            ("load", json!(missing), "execution_failed", ran, missing),
            (
                "save",
                json!("Command save not found"),
                "ipc_not_allowed",
                did_not,
                "hint: grant the command",
            ),
            (
                "save",
                json!(
                    "save explicitly denied on origin local\n\nreferenced by: capability: main, permission: deny-save"
                ),
                "ipc_not_allowed",
                did_not,
                "permission: deny-save",
            ),
            (
                "plugin:store|save",
                json!("Command plugin:store|save not allowed by ACL"),
                "ipc_not_allowed",
                did_not,
                "not allowed by ACL",
            ),
        ] {
            let invoke = format!("async () => {{ throw {thrown}; }}");
            let Some(response) = call(command, &invoke).await else {
                eprintln!("node unavailable; skipping");
                return;
            };
            assert!(!response.requires_quarantine(), "{message}");
            let outcome = response.outcome.unwrap();
            assert_eq!(outcome.execution, ExecutionStatus::Failed);
            assert_eq!(outcome.effect, effect, "{message}");
            let error = outcome.error.unwrap();
            assert_eq!(error.code, code, "{message}");
            assert!(error.message.contains(message), "{}", error.message);
        }
    }

    #[tokio::test]
    async fn a_command_that_takes_too_long_may_still_be_running() {
        let (bridge, mut rx) = test_queued_bridge().await;
        let page = async {
            while let Some(sent) = rx.recv().await {
                let sent: Value = serde_json::from_str(&sent).unwrap();
                if !sent["script"].as_str().unwrap().contains("tauri.invoke") {
                    let alive = json!({"id": sent["id"], "result": 1});
                    test_page_message(&bridge, alive).await;
                }
            }
        };
        let call = ipc_execute_command("c", "import", None, "main", Some(80), &bridge);
        let response = tokio::select! { response = call => response, () = page => unreachable!() };
        assert!(response.requires_quarantine());
        let error = response.outcome.unwrap().error.unwrap();
        assert_eq!(error.code, "outcome_unknown");
        assert!(error.message.contains("import did not return within 80 ms"));
        assert!(error.message.contains("timeoutMs"));
    }

    #[tokio::test]
    async fn a_command_is_called_from_the_window_that_was_named() {
        // Only `main` has a page here.
        let (bridge, mut rx) = test_queued_bridge().await;
        let call = ipc_execute_command("c", "save", None, "settings", Some(50), &bridge).await;
        let outcome = call.outcome.unwrap();
        assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_call_without_a_command_or_with_a_wrong_limit_is_not_sent() {
        let (bridge, mut rx) = test_queued_bridge().await;
        for (command, timeout_ms) in [
            ("", None),
            (" ", None),
            ("save", Some(0)),
            ("save", Some(600_001)),
        ] {
            let refused =
                ipc_execute_command("c", command, None, "main", timeout_ms, &bridge).await;
            let outcome = refused.outcome.unwrap();
            assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
            assert_eq!(outcome.error.unwrap().code, "invalid_arguments");
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn tauri_ipc_refusals_are_recognised_as_effect_free() {
        use super::ipc_denied_before_running as denied;
        assert!(denied(
            "plugin:dialog|open",
            "dialog.open not allowed. Plugin not found"
        ));
        assert!(denied(
            "plugin:window|close",
            "window.close not allowed. Permissions associated with this command: core:window:allow-close"
        ));
        assert!(denied(
            "save_file",
            "save_file not allowed on window \"main\", webview \"main\", URL: local"
        ));
        assert!(denied("save_file", "Command save_file not found"));
        assert!(denied(
            "plugin:fs|read",
            "Error: fs.read not allowed on origin [local]. Please create a capability that has this origin on the context field.\n\nFound matches for: "
        ));
        assert!(denied(
            "plugin:fs|read",
            "fs.read explicitly denied on origin remote: http://localhost:8080/\n\nreferenced by: capability: main, permission: deny-read"
        ));
        // Release builds say no more than this.
        assert!(denied("save_file", "Command save_file not allowed by ACL"));
        assert!(denied(
            "plugin:fs|read",
            "Command plugin:fs|read not allowed by ACL"
        ));
        assert!(denied("plugin:fs|read", "Command read not found"));
        assert!(denied("plugin:fs|read", "plugin fs not found"));
        // The command's own failure is not a refusal, and neither is another
        // command's denial text.
        assert!(!denied(
            "save_file",
            "disk full: save_file not allowed to grow"
        ));
        assert!(!denied("save_file", "other not allowed. Command not found"));
        assert!(!denied("save_file", "plugin fs not found"));
        for own_failure in [
            "save_file explicitly denied by the user",
            "save_file explicitly denied on origin server",
            "save_file not allowed after partial upload of 3 of 7 files",
            "save_file not allowed on origin https://app.example.com",
        ] {
            assert!(!denied("save_file", own_failure), "{own_failure}");
        }
        assert!(!denied("save_file", "Command other not allowed by ACL"));
    }

    /// What the version of Tauri in `Cargo.lock` answers when the window `main`
    /// at `url` calls `command`. Its plugin `store` has the command `save`.
    fn refusal(command: &str, url: &str, capability: Option<Value>) -> String {
        use tauri::ipc::CallbackFn;
        use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
        use tauri::utils::acl::{capability::Capability, manifest::Manifest, resolved::Resolved};
        let permission = |effect: &str| json!({"identifier": format!("{effect}-save"), "commands": {effect: ["save"]}});
        let manifest: Manifest = serde_json::from_value(json!({
            "permissions": {"allow-save": permission("allow"), "deny-save": permission("deny")},
            "permission_sets": {}
        }))
        .unwrap();
        let capability: Option<Capability> =
            capability.map(|capability| serde_json::from_value(capability).unwrap());
        let acl = [("store".to_string(), manifest)].into();
        let resolved = Resolved::resolve(
            &acl,
            capability.map(|c| ("test".into(), c)).into_iter().collect(),
            tauri::utils::platform::Target::current(),
        )
        .unwrap();
        let mut context = mock_context(noop_assets());
        *context.runtime_authority_mut() = tauri::runtime_authority!(acl, resolved);
        let app = mock_builder().build(context).unwrap();
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let request = tauri::webview::InvokeRequest {
            cmd: command.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: url.parse().unwrap(),
            body: Default::default(),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.into(),
        };
        let refused = get_ipc_response(&window, request).unwrap_err();
        refused.as_str().unwrap().to_owned()
    }

    #[test]
    fn the_words_of_this_version_of_tauri_are_known() {
        let local = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let remote = "https://app.example.com/page";
        let grant = |permission: &str, window: &str| {
            Some(json!({
                "identifier": "test", "windows": [window], "permissions": [permission],
                "remote": {"urls": ["https://*.example.com"]}
            }))
        };
        let (allow, deny) = ("store:allow-save", "store:deny-save");
        for (command, url, capability, words) in [
            ("save", local, None, "Command save not found"),
            (
                "plugin:other|save",
                local,
                None,
                "other.save not allowed. Plugin not found",
            ),
            (
                "plugin:store|load",
                local,
                None,
                "store.load not allowed. Command not found",
            ),
            (
                "plugin:store|save",
                local,
                None,
                "store.save not allowed. Permissions associated with this command: store:allow-save",
            ),
            (
                "plugin:store|save",
                local,
                grant(allow, "settings"),
                "store.save not allowed on window \"main\", webview \"main\", URL: local",
            ),
            (
                "plugin:store|save",
                remote,
                grant(allow, "settings"),
                "store.save not allowed on window \"main\", webview \"main\", URL: https://app.example.com/page",
            ),
            (
                "plugin:store|save",
                local,
                grant(deny, "main"),
                "store.save explicitly denied on origin local",
            ),
            (
                "plugin:store|save",
                remote,
                grant(deny, "main"),
                "store.save explicitly denied on origin remote: https://app.example.com/page",
            ),
        ] {
            let refusal = refusal(command, url, capability);
            assert!(refusal.starts_with(words), "{refusal}");
            assert!(ipc_denied_before_running(command, &refusal), "{refusal}");
            assert!(tauri_acl_denial(&format!("Error: {refusal}")), "{refusal}");
        }
        let command = "plugin:store|save";
        let missing = refusal(command, local, grant(allow, "main"));
        assert_eq!(missing, "plugin store not found");
        assert!(ipc_denied_before_running(command, &missing));
    }

    #[test]
    fn a_script_stopped_by_a_refusal_is_recognised_whatever_it_called() {
        for refusal in [
            "store.save explicitly denied on origin local\n\nreferenced by: capability: main, permission: deny-save",
            "Uncaught (in promise) Command plugin:store|save not allowed by ACL",
            "Error: Command save not allowed by ACL",
        ] {
            assert!(tauri_acl_denial(refusal), "{refusal}");
        }
        for own_failure in [
            "The user explicitly denied on origin",
            "Command save not allowed by ACL rule 7 of the server",
            "save explicitly denied by the user",
            "save explicitly denied on origin server",
            "request not allowed on origin https://app.example.com",
            "drag not allowed on window \"settings\"",
        ] {
            assert!(!tauri_acl_denial(own_failure), "{own_failure}");
        }
    }
}
