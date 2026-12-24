//! MCP tools of the standalone server, and their calls to a connected app.

use connector_client::batch::{self, BatchSpec};
use connector_client::discovery::{self, ConnectionOptions, InstanceStatus};
use connector_client::outcome::legacy_outcome;
use connector_client::setup;
use connector_client::tool_command::{
    self, client_timeout_ms, tool_arguments, tool_command, tool_result, ToolArgumentError,
};
use connector_client::{ConnectorClient, ConnectorError, Reply};
use serde_json::{json, Value};

use crate::session::running_apps;

// Vendored byte-for-byte from plugin/src/mcp_tool_schema.rs (the canonical copy) so the
// published crate is self-contained; the vendored_schema_matches_plugin_source test enforces it.
#[path = "mcp_tool_schema.rs"]
mod embedded_mcp_tool_schema;

pub use embedded_mcp_tool_schema::server_instructions;

/// Names the app in a request that stands alone.
const APP_ARGUMENT: &str = "appInstanceId";

/// The `tools/list` result: the tools both servers share plus
/// `driver_session`. `core` leaves only the everyday ones.
pub fn tool_definitions(core: bool) -> Value {
    let mut list = embedded_mcp_tool_schema::tool_definitions();
    if let Some(tools) = list["tools"].as_array_mut() {
        tools.push(json!({
            "name": "driver_session",
            "description": "The connection to the app. Tools connect by themselves, also after the app restarted; use this to see which app they reach or to choose another one.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop", "status"] },
                    "host": { "type": "string" },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535, "description": "WebSocket port, see list_devices" },
                    "appInstanceId": { "type": "string", "description": "See list_devices" }
                },
                "required": ["action"]
            }
        }));
    }
    if core {
        embedded_mcp_tool_schema::keep_core_tools(&mut list);
    }
    list
}

/// The list for requests that stand alone. None of them can choose an app for
/// the next one as `driver_session` does, so each tool that needs an app takes
/// its id.
pub fn stateless_definitions(core: bool) -> Value {
    let mut list = tool_definitions(core);
    if let Some(tools) = list["tools"].as_array_mut() {
        tools.retain(|tool| tool["name"] != "driver_session");
        let app = json!({ "type": "string", "description": "Another app, see list_devices" });
        for tool in tools {
            if !tool["name"].as_str().is_some_and(is_local) {
                tool["inputSchema"]["properties"][APP_ARGUMENT] = app.clone();
            }
        }
    }
    list
}

/// Take the app that a request which stands alone names out of its arguments.
pub fn take_app(name: &str, args: &mut Value) -> Result<Option<String>, ConnectorError> {
    // The tools that need no app do not take it either.
    let args = args.as_object_mut().filter(|_| !is_local(name));
    match args.and_then(|args| args.remove(APP_ARGUMENT)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => Ok(Some(id)),
        Some(_) => {
            let message = format!("'{APP_ARGUMENT}' must be a string");
            Err(refused(ToolArgumentError::invalid(message)))
        }
    }
}

/// Refuse bad arguments. Done before an app is looked for, so that a mistake
/// is not reported as a missing app.
pub fn check(name: &str, args: &Value) -> Result<(), ConnectorError> {
    match tool_command(name, args) {
        // This server answers it, or nobody does.
        Err(error) if error.code() == "unsupported_feature" => tool_arguments(name, args),
        checked => checked,
    }
    .and_then(|args| match name {
        "batch_actions" => BatchSpec::parse(&args)
            .map(drop)
            .map_err(ToolArgumentError::invalid),
        _ => Ok(()),
    })
    .map_err(refused)
}

/// Whether this server answers the tool without an app.
pub fn is_local(name: &str) -> bool {
    matches!(name, "get_setup_instructions" | "list_devices")
}

/// Answer a `tools/call`, except for `driver_session`.
pub async fn call_tool(client: &ConnectorClient, host: &str, name: &str, args: &Value) -> Value {
    let reply = if name == "batch_actions" {
        run_batch(client, host, args).await
    } else {
        run_tool(client, host, name, args).await
    };
    match reply {
        Ok(reply) => tool_result(name, args, Ok(reply.result), reply.outcome.as_ref()),
        Err(error) => failed(name, error),
    }
}

/// The `tools/call` result of a call that failed with `error`.
pub fn failed(name: &str, error: ConnectorError) -> Value {
    tool_result(name, &Value::Null, Err(error.into()), None)
}

/// Run one tool call and return its raw result, for the CLI's `batch` and
/// `workflow` commands.
pub async fn dispatch_tool(
    client: &ConnectorClient,
    host: &str,
    _port: u16,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    Ok(run_tool(client, host, name, args).await?.result)
}

/// Classify only the workflow report contract, never arbitrary business JSON.
/// 0 = completed, 1 = known failure, 2 = running/paused/unknown.
pub fn workflow_result_exit_code(report: &Value) -> i32 {
    tool_command::workflow_exit_code(report)
}

async fn run_tool(
    client: &ConnectorClient,
    host: &str,
    name: &str,
    args: &Value,
) -> Result<Reply, ConnectorError> {
    if is_local(name) {
        tool_arguments(name, args).map_err(refused)?;
        let result = match name {
            "list_devices" => list_devices(host).await,
            _ => json!(setup::instructions(env!("CARGO_PKG_VERSION"))),
        };
        return Ok(Reply {
            result,
            outcome: None,
        });
    }
    let command = tool_command(name, args).map_err(refused)?;
    match command["type"].as_str() {
        Some("inspection") => {
            let sized = tool_arguments(name, args).map_err(refused)?;
            let sized = sized.get("maxBytes").is_some();
            inspect(client, name, &command["args"], sized).await
        }
        Some("workflow") => run_workflow(client, name, command).await,
        _ => {
            if let Some(feature) = newer_feature(&command) {
                require_newer_plugin(client, &feature).await?;
            }
            let timeout = client_timeout_ms(&command);
            client.call(command, timeout).await
        }
    }
}

fn refused(error: ToolArgumentError) -> ConnectorError {
    let report = json!({ "error": error.to_string(), "outcome": error.outcome() });
    ConnectorError::parse(&report.to_string())
}

async fn inspect(
    client: &ConnectorClient,
    name: &str,
    args: &Value,
    sized: bool,
) -> Result<Reply, ConnectorError> {
    let mut result = client.inspect(name, args).await;
    // `tool_command` limits the size of every image. Plugins up to 0.17.12
    // refuse the argument, before they capture anything.
    if let (false, Some(_), Err(error)) = (sized, args.get("maxBytes"), &result) {
        if ConnectorError::parse(error).code() == "invalid_arguments" {
            let mut args = args.clone();
            args.as_object_mut().map(|args| args.remove("maxBytes"));
            result = client.inspect(name, &args).await;
        }
    }
    match result {
        Ok(result) => Ok(Reply {
            result,
            outcome: None,
        }),
        Err(error) => Err(ConnectorError::parse(&error)),
    }
}

async fn run_workflow(
    client: &ConnectorClient,
    name: &str,
    mut command: Value,
) -> Result<Reply, ConnectorError> {
    let status = json!({ "type": "bridge_status" });
    let status = client.call(status, client_timeout_ms(&Value::Null)).await?;
    if status.result["workflowProtocolVersion"] != 1 {
        return Err(ConnectorError::parse(
            "capability_unavailable: the app's tauri-plugin-connector has no workflows; update it and restart the app",
        ));
    }
    if name != "workflow_capabilities" {
        let args = &mut command["args"];
        if args.get("authToken").is_none() {
            if let Some(token) = discovery::workflow_token() {
                args["authToken"] = json!(token);
            }
        }
        if status.result["inspectionProtocolVersion"] == 1 {
            client
                .verify_app_identity(args["authToken"].as_str())
                .await
                .map_err(|error| ConnectorError::parse(&error))?;
        }
    }
    let timeout = client_timeout_ms(&command);
    client.call(command, timeout).await
}

/// The part of `command` that plugins up to 0.17.12 ignore without a word,
/// take for something else, or refuse without saying why.
fn newer_feature(command: &Value) -> Option<String> {
    let has = |field: &str| match command.get(field) {
        // `false` and an empty list say the same as no field.
        None | Some(Value::Bool(false)) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    };
    let given = |fields: &[&str]| {
        let field = fields.iter().find(|field| has(field))?;
        Some(format!("'{field}'"))
    };
    let given_with = |field: &str, other: &str, value: &str| {
        let both = has(field) && command[other] == value;
        both.then(|| format!("'{field}' with {other} '{value}'"))
    };
    let action = |new: &[&str]| {
        let action = new.iter().find(|action| command["action"] == **action)?;
        Some(format!("action '{action}'"))
    };
    match command["type"].as_str()? {
        "dom_snapshot" => given(&["time_budget_ms"]),
        "get_cached_dom" => given(&["max_chars", "include_html"]),
        "find_element" => given(&["limit"]),
        "search_snapshot" => given(&["fresh"]),
        "interact" if command["action"] == "scroll" && !has("selector") && !has("x") => {
            Some("action 'scroll' without a selector".into())
        }
        "interact" => action(&["scroll-into-view", "check", "uncheck", "select"]),
        "webview_act_and_verify" => action(&["scroll-into-view", "check", "uncheck"]),
        // They know check and uncheck, but only for native checkboxes: a
        // switch that is on gets a click, which turns it off.
        "locator" => action(&[
            "double-click",
            "scroll-into-view",
            "select",
            "check",
            "uncheck",
        ]),
        // They leave out a modifier they do not know and press the bare key.
        "keyboard" => {
            let modifiers = command["modifiers"].as_array()?.iter();
            let mut names = modifiers.filter_map(Value::as_str);
            let new = names.find(|name| ["command", "option"].contains(&&*name.to_lowercase()))?;
            Some(format!("modifier '{new}'"))
        }
        "ipc_execute_command" if command["window_id"] != "main" => given(&["window_id"]),
        "ipc_execute_command" => given(&["timeout_ms"]),
        // They end the recording of every event, not only of these.
        "ipc_listen" => given(&["window_id"]).or_else(|| given_with("events", "action", "stop")),
        "console_logs" | "ipc_get_captured" | "event_get_captured" => given(&["since_mark"]),
        "read_log_file" => {
            given(&["since_mark", "previous"]).or_else(|| given_with("level", "source", "runtime"))
        }
        _ => None,
    }
}

async fn require_newer_plugin(
    client: &ConnectorClient,
    feature: &str,
) -> Result<(), ConnectorError> {
    let status = json!({ "type": "bridge_status" });
    let status = client.call(status, client_timeout_ms(&Value::Null)).await?;
    // The version alone does not tell a plugin built from newer sources.
    if status.result.get("refusedHandshakes").is_some() {
        return Ok(());
    }
    let version = status.result["pluginVersion"].as_str().unwrap_or("older");
    Err(ConnectorError::parse(&format!(
        "capability_unavailable: {feature} needs a tauri-plugin-connector newer than 0.17.12 in the app, which has {version}; update it and restart the app"
    )))
}

async fn run_batch(
    client: &ConnectorClient,
    host: &str,
    args: &Value,
) -> Result<Reply, ConnectorError> {
    let spec = tool_arguments("batch_actions", args).map_err(refused)?;
    let report = batch::run_from_value_outcomes(&spec, |tool, args| {
        // Boxed, because the scheduler passes it on: see `McpServer`.
        Box::pin(async move {
            let reply = if tool.starts_with("workflow_") {
                Err(ConnectorError::parse(
                    "unsupported_feature: workflow lifecycle operations cannot be nested",
                ))
            } else {
                run_tool(client, host, &tool, &args).await
            };
            match reply {
                Ok(Reply {
                    result,
                    outcome: Some(mut outcome),
                }) => {
                    outcome.data = result;
                    outcome
                }
                Ok(reply) => legacy_outcome(&tool, reply.result),
                Err(error) => error.into_outcome(),
            }
        })
    })
    .await
    .map_err(|error| refused(ToolArgumentError::invalid(error)))?;
    Ok(Reply {
        result: json!(report),
        outcome: None,
    })
}

async fn list_devices(host: &str) -> Value {
    let cwd = ConnectionOptions::from_current_dir().cwd;
    let mut devices = Vec::new();
    let mut unverified = Vec::new();
    for InstanceStatus {
        instance,
        pid_alive,
        identity,
        error,
        ..
    } in running_apps(&cwd, host).await
    {
        if let Some(app) = identity {
            devices.push(json!({
                "host": host,
                "port": instance.ws_port,
                "appId": app.app_id,
                "appInstanceId": app.app_instance_id,
                "pid": app.pid,
                "appName": app.app_name,
                "projectName": app.project_name,
                "projectRoot": app.project_root,
                "pluginVersion": app.plugin_version,
                "identityVerified": true
            }));
        } else if pid_alive {
            unverified.push(json!({
                "host": host,
                "port": instance.ws_port,
                "appId": instance.app_id,
                "error": error
            }));
        }
    }
    json!({ "count": devices.len(), "devices": devices, "unverified": unverified })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn tools() -> Vec<Value> {
        let list = tool_definitions(false);
        list["tools"].as_array().unwrap().clone()
    }

    fn name(tool: &Value) -> &str {
        tool["name"].as_str().unwrap()
    }

    fn properties(tool: &Value) -> &Map<String, Value> {
        tool["inputSchema"]["properties"].as_object().unwrap()
    }

    /// Whether the checks here accept the call. `None` when it goes to one of
    /// the app's services, which check their arguments themselves.
    fn accepted(name: &str, args: &Value) -> Option<bool> {
        let by_the_app = tool_command(name, args).is_ok_and(|command| {
            matches!(command["type"].as_str(), Some("inspection" | "workflow"))
        });
        (!by_the_app).then(|| check(name, args).is_ok())
    }

    /// Arguments with a valid value for everything the schema requires.
    fn required_arguments(tool: &Value) -> Value {
        let required = tool["inputSchema"]["required"].as_array();
        let args = required.into_iter().flatten().map(|name| {
            let name = name.as_str().unwrap();
            let schema = &properties(tool)[name];
            let value = match (&schema["enum"], schema["type"].as_str()) {
                (Value::Array(values), _) => values[0].clone(),
                (_, Some("array")) => json!([{ "tool": "a" }]),
                _ => json!("a"),
            };
            (name.to_owned(), value)
        });
        Value::Object(args.collect())
    }

    #[test]
    fn vendored_schema_matches_plugin_source() {
        let vendored = include_str!("mcp_tool_schema.rs");
        let canonical_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../plugin/src/mcp_tool_schema.rs"
        );
        let canonical = std::fs::read_to_string(canonical_path)
            .expect("plugin schema source readable (parity test must run from the workspace)");
        assert_eq!(
            vendored, canonical,
            "crates/mcp-server/src/mcp_tool_schema.rs is out of sync with \
             plugin/src/mcp_tool_schema.rs — re-copy the canonical file"
        );
    }

    #[test]
    fn standalone_tools_are_embedded_plus_driver_session() {
        let embedded = embedded_mcp_tool_schema::tool_definitions();
        let embedded = embedded["tools"].as_array().unwrap();
        let all = tools();
        assert_eq!(all[..embedded.len()], embedded[..]);
        assert_eq!(name(&all[embedded.len()]), "driver_session");
        // Pin the totals so accidental additions/deletions are caught.
        assert_eq!((embedded.len(), all.len()), (47, 48));

        let core = tool_definitions(true);
        let core: Vec<_> = core["tools"].as_array().unwrap().iter().map(name).collect();
        assert_eq!(core.len(), embedded_mcp_tool_schema::CORE_TOOLS.len());
    }

    #[test]
    fn tools_take_the_app_where_no_session_keeps_it() {
        let list = stateless_definitions(false);
        let list = list["tools"].as_array().unwrap();
        // All but `driver_session`, which is the last one.
        assert_eq!(list.len(), tools().len() - 1);
        for (alone, tool) in list.iter().zip(&tools()) {
            assert_eq!(name(alone), name(tool));
            let mut arguments = properties(alone).clone();
            let app = arguments.remove(APP_ARGUMENT);
            let explained = app.map(|app| app["description"].to_string().contains("list_devices"));
            let expected = (!is_local(name(tool))).then_some(true);
            assert_eq!(explained, expected, "{}", name(tool));
            // It has not taken the place of another argument.
            assert_eq!(&arguments, properties(tool), "{}", name(tool));
        }
        let core = stateless_definitions(true);
        let core = core["tools"].as_array().unwrap().len();
        assert_eq!(core, embedded_mcp_tool_schema::CORE_TOOLS.len() - 1);
    }

    /// An argument that takes a value from another tool is useless without it.
    #[test]
    fn the_core_list_has_the_tools_that_its_arguments_need() {
        let all = tools();
        for list in [tool_definitions(true), stateless_definitions(true)] {
            let list = list["tools"].as_array().unwrap();
            for tool in list {
                for (argument, schema) in properties(tool) {
                    let text = schema["description"].as_str().unwrap_or_default();
                    for source in all.iter().map(name).filter(|name| text.contains(name)) {
                        let listed = list.iter().any(|tool| name(tool) == source);
                        assert!(listed, "{} {argument} needs {source}", name(tool));
                    }
                }
            }
        }
    }

    /// Model APIs refuse these keywords at the root of a tool's schema.
    #[test]
    fn every_schema_is_a_plain_object_at_its_root() {
        for tool in tools() {
            let schema = tool["inputSchema"].as_object().unwrap();
            assert_eq!(schema["type"], "object", "{}", name(&tool));
            for keyword in ["oneOf", "anyOf", "allOf", "enum", "not"] {
                assert!(!schema.contains_key(keyword), "{} {keyword}", name(&tool));
            }
        }
    }

    #[test]
    fn schemas_list_exactly_the_arguments_that_tools_take() {
        // Accepted from older callers, but without an effect worth describing.
        let unlisted = [
            ("webview_screenshot", "allowWindowPreparation"),
            ("webview_screenshot", "redaction"),
            ("webview_screenshot", "overwrite"),
        ];
        for tool in tools() {
            let mut taken = tool_command::argument_names(name(&tool)).unwrap();
            taken.retain(|argument| !unlisted.contains(&(name(&tool), argument)));
            taken.sort_unstable();
            let mut listed: Vec<_> = properties(&tool).keys().map(String::as_str).collect();
            listed.sort_unstable();
            assert_eq!(listed, taken, "{}", name(&tool));
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
    }

    #[test]
    fn schemas_and_argument_checks_agree() {
        for tool in &tools() {
            let name = name(tool);
            let minimal = required_arguments(tool);
            let takes =
                |args: Value| assert_ne!(accepted(name, &args), Some(false), "{name} {args}");
            let refuses =
                |args: Value| assert_ne!(accepted(name, &args), Some(true), "{name} {args}");
            takes(minimal.clone());
            for required in minimal.as_object().unwrap().keys() {
                let mut args = minimal.clone();
                args.as_object_mut().unwrap().remove(required);
                refuses(args);
            }
            for (argument, schema) in properties(tool) {
                let with = |value: Value| {
                    let mut args = minimal.clone();
                    args[argument] = value;
                    args
                };
                for (limit, beyond) in [("minimum", -1), ("maximum", 1)] {
                    if let ("integer", Some(at)) = (
                        schema["type"].as_str().unwrap_or_default(),
                        schema[limit].as_i64(),
                    ) {
                        takes(with(json!(at)));
                        refuses(with(json!(at + beyond)));
                    }
                }
                if schema["type"].as_str().is_some_and(|kind| kind != "object") {
                    refuses(with(json!({ "wrong": "type" })));
                }
            }
        }
    }

    #[test]
    fn schemas_name_the_defaults_that_calls_get() {
        for tool in tools() {
            let Ok(command) = tool_command(name(&tool), &required_arguments(&tool)) else {
                continue;
            };
            for (argument, schema) in properties(&tool) {
                let field: String = argument
                    .chars()
                    .flat_map(|c| [c.is_ascii_uppercase().then_some('_'), Some(c)])
                    .flatten()
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                let given = required_arguments(&tool).get(argument).is_some();
                match command.get(&field).filter(|_| !given) {
                    Some(sent) => assert_eq!(&schema["default"], sent, "{} {field}", name(&tool)),
                    // The app fills it in.
                    None => continue,
                }
            }
        }
    }

    /// Every client pays for this text in every conversation.
    #[test]
    fn the_tool_list_stays_small() {
        let size = |core| tool_definitions(core).to_string().len();
        assert!(size(false) < 38_000, "{}", size(false));
        assert!(size(true) < 16_500, "{}", size(true));
    }

    #[test]
    fn references_inside_a_schema_lead_somewhere() {
        fn check(value: &Value, root: &Value) {
            if let Some(reference) = value.get("$ref").and_then(Value::as_str) {
                let target = root.pointer(reference.strip_prefix('#').unwrap());
                assert!(target.is_some(), "broken schema reference {reference}");
            }
            let inner: Vec<&Value> = match value {
                Value::Object(fields) => fields.values().collect(),
                Value::Array(items) => items.iter().collect(),
                _ => return,
            };
            inner.into_iter().for_each(|value| check(value, root));
        }
        for tool in tools() {
            check(&tool["inputSchema"], &tool["inputSchema"]);
        }
    }

    #[test]
    fn old_plugins_are_not_sent_what_they_would_ignore() {
        for (tool, args, feature) in [
            (
                "webview_dom_snapshot",
                json!({"timeBudgetMs": 9}),
                "'time_budget_ms'",
            ),
            (
                "get_cached_dom",
                json!({"includeHtml": true}),
                "'include_html'",
            ),
            (
                "webview_find_element",
                json!({"selector": "a", "limit": 1}),
                "'limit'",
            ),
            (
                "webview_interact",
                json!({"action": "select"}),
                "action 'select'",
            ),
            (
                "webview_interact",
                json!({"action": "scroll"}),
                "action 'scroll' without a selector",
            ),
            (
                "webview_act_and_verify",
                json!({"action": "check"}),
                "action 'check'",
            ),
            (
                "webview_locator",
                json!({"action": "double-click"}),
                "action 'double-click'",
            ),
            (
                "webview_locator",
                json!({"role": "switch", "action": "check"}),
                "action 'check'",
            ),
            (
                "webview_locator",
                json!({"role": "switch", "action": "uncheck"}),
                "action 'uncheck'",
            ),
            (
                "webview_keyboard",
                json!({"action": "press", "key": "a", "modifiers": ["shift", "Command"]}),
                "modifier 'Command'",
            ),
            (
                "ipc_execute_command",
                json!({"command": "a", "timeoutMs": 1}),
                "'timeout_ms'",
            ),
            (
                "ipc_listen",
                json!({"action": "start", "windowId": "main"}),
                "'window_id'",
            ),
            (
                "ipc_listen",
                json!({"action": "stop", "events": ["a"]}),
                "'events' with action 'stop'",
            ),
            (
                "ipc_get_captured",
                json!({"sinceMark": "m"}),
                "'since_mark'",
            ),
            (
                "read_log_file",
                json!({"source": "ipc", "previous": true}),
                "'previous'",
            ),
            (
                "read_log_file",
                json!({"source": "runtime", "level": "error"}),
                "'level' with source 'runtime'",
            ),
        ] {
            let command = tool_command(tool, &args).unwrap();
            assert_eq!(newer_feature(&command).as_deref(), Some(feature), "{tool}");
        }
        // Nothing a caller did not ask for.
        for tool in tools() {
            if let Ok(command) = tool_command(name(&tool), &required_arguments(&tool)) {
                assert_eq!(newer_feature(&command), None, "{command}");
            }
        }
        // And nothing that they do as well.
        for (tool, args) in [
            ("get_cached_dom", json!({"includeHtml": false})),
            (
                "webview_interact",
                json!({"action": "scroll", "selector": "a"}),
            ),
            (
                "webview_interact",
                json!({"action": "scroll", "x": 1, "y": 1}),
            ),
            ("webview_locator", json!({"text": "a", "action": "click"})),
            (
                "webview_keyboard",
                json!({"action": "press", "modifiers": ["meta", "alt"]}),
            ),
            ("ipc_listen", json!({"action": "stop", "events": []})),
            ("ipc_listen", json!({"action": "start", "events": ["a"]})),
            (
                "read_log_file",
                json!({"source": "console", "level": "error"}),
            ),
        ] {
            let command = tool_command(tool, &args).unwrap();
            assert_eq!(newer_feature(&command), None, "{command}");
        }
    }
}
