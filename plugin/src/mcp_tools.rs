//! The embedded MCP server's tools. A call becomes the command a WebSocket
//! client would send and is handled the same way.

use connector_client::tool_command::{
    ToolArgumentError, tool_arguments, tool_command, tool_result,
};
use connector_client::{batch, setup};
use serde_json::{Value, json};

use crate::bridge::Bridge;
use crate::protocol::{Command, Response, ResponsePayload};
use crate::state::PluginState;

pub use crate::mcp_tool_schema::tool_definitions;

/// Run one tool call and shape its reply as an MCP result.
pub async fn call_tool(
    name: &str,
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Value {
    let response = if name == "batch_actions" {
        run_batch(args, bridge, app, state).await
    } else {
        run_tool(name, args, bridge, app, state).await
    };
    let reply = match response.payload {
        ResponsePayload::Success { result } => Ok(result),
        ResponsePayload::Error { error } => Err(error),
    };
    tool_result(name, args, reply, response.outcome.as_ref())
}

async fn run_tool(
    name: &str,
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    let answer = match name {
        "get_setup_instructions" => json!(setup::instructions(env!("CARGO_PKG_VERSION"))),
        "list_devices" => {
            let devices: Vec<Value> = app.map(crate::identity::app_identity).into_iter().collect();
            json!({ "count": devices.len(), "devices": devices })
        }
        _ => {
            return match command(name, args) {
                Ok(command) => {
                    crate::server::handle_command("mcp".into(), command, bridge, app, state).await
                }
                Err(error) => refused(&error),
            };
        }
    };
    match tool_arguments(name, args) {
        Ok(_) => Response::success("mcp".into(), answer),
        Err(error) => refused(&error),
    }
}

/// The command this tool call stands for.
fn command(name: &str, args: &Value) -> Result<Command, ToolArgumentError> {
    serde_json::from_value(tool_command(name, args)?).map_err(|error| {
        ToolArgumentError::invalid(format!("{name} did not accept its arguments: {error}"))
    })
}

fn refused(error: &ToolArgumentError) -> Response {
    Response::not_dispatched("mcp".into(), error.code(), error.to_string())
}

async fn run_batch(
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    let spec = match tool_arguments("batch_actions", args) {
        Ok(spec) => spec,
        Err(error) => return refused(&error),
    };
    let report = batch::run_from_value_outcomes(&spec, |tool, args| {
        // Boxed, because the scheduler passes it on: see `McpServer`.
        Box::pin(async move {
            let response = if crate::workflow::resources::client_gone() {
                Response::not_dispatched(
                    "mcp".into(),
                    "cancelled_before_dispatch",
                    "The client disconnected or cancelled the batch before this action; it did not run",
                )
            } else if tool.starts_with("workflow_") {
                Response::not_dispatched(
                    "mcp".into(),
                    "unsupported_feature",
                    "workflow lifecycle operations cannot be nested",
                )
            } else {
                run_tool(&tool, &args, bridge, app, state).await
            };
            response.into_outcome(&tool)
        })
    })
    .await;
    match report {
        Ok(report) => Response::success("mcp".into(), json!(report)),
        Err(error) => Response::not_dispatched("mcp".into(), "invalid_arguments", error),
    }
}

/// Single application-side inspection entry point shared by external WS and embedded MCP.
pub(crate) async fn inspection_call(
    name: &str,
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Result<Value, Value> {
    let generation = state.workflow.inspection_authorize(args)?;
    if name == "webview_screenshot"
        && let Some(target) = args.get("target")
    {
        connector_client::inspection::validate_static_locator(target)?;
    }
    let result = match name {
        "webview_select_element" => crate::picker::handle(args, bridge, app, state).await,
        "ipc_capture" | "ipc_query" => crate::capture::handle(name, args, state, bridge).await,
        "webview_screenshot" => crate::screenshot::handle(args, bridge, app, state).await,
        "artifact_list" | "artifact_read" | "artifact_compare" | "artifact_prune" => {
            let args = connector_client::inspection::protected_artifact_args(args)?;
            if name == "artifact_read"
                && args
                    .get("artifactId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.contains(":picker:") && id.ends_with(":image"))
            {
                crate::picker::artifact_read(args["artifactId"].as_str().unwrap(), &args, state)
            } else {
                crate::screenshot::artifact_handle(name, &args, state)
            }
        }
        "app_identity" => {
            if !args
                .as_object()
                .is_some_and(|m| m.keys().all(|k| k == "authToken"))
            {
                return Err(
                    json!({"code":"invalid_arguments","message":"app_identity only accepts authToken"}),
                );
            }
            app.map(crate::identity::app_identity).ok_or_else(
                || json!({"code":"unavailable","message":"application handle unavailable"}),
            )
        }
        "runtime_health" => crate::health::query(bridge, args)
            .await
            .map_err(|message| json!({"code":"invalid_arguments","message":message})),
        _ => Err(json!({"code":"unsupported_feature","message":"unknown inspection operation"})),
    }?;
    if !state.workflow.inspection_authorized(generation) {
        return Err(json!({"code":"unauthorized","message":"inspection authorization revoked"}));
    }
    Ok(result)
}

pub(crate) async fn inspection_response(
    id: &str,
    name: &str,
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    match inspection_call(name, args, bridge, app, state).await {
        Ok(report) => Response::success(id.into(), report),
        Err(error) => Response::error(id.into(), error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_state(name: &str) -> (std::path::PathBuf, PluginState) {
        let directory = std::env::temp_dir().join(format!("{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = PluginState::new(directory.clone()).unwrap();
        (directory, state)
    }

    /// Tool calls and their commands. The standalone server is tested against
    /// the same table, so the two cannot drift apart.
    fn table() -> Vec<Value> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../crates/mcp-server/tests/tool-commands.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn every_tool_call_becomes_its_command() {
        for call in table() {
            let name = call["tool"].as_str().unwrap();
            let Some(fields) = call["command"].as_object() else {
                let error = command(name, &call["args"]).err().unwrap();
                assert_eq!(error.code(), "unsupported_feature", "{name}");
                continue;
            };
            let parsed = json!(command(name, &call["args"]).unwrap());
            // `Command` drops fields it does not know: every one must arrive.
            for (field, expected) in fields {
                let same = &parsed[field] == expected
                    || expected.is_number() && parsed[field].as_f64() == expected.as_f64();
                assert!(same, "{name}: {field} is {}, not {expected}", parsed[field]);
            }
        }
    }

    /// The schema describes them in words, because the app fills them in.
    #[test]
    fn the_schema_says_what_a_plain_screenshot_returns() {
        let list = crate::mcp_tool_schema::tool_definitions();
        let mut tools = list["tools"].as_array().unwrap().iter();
        let tool = tools.find(|tool| tool["name"] == "webview_screenshot");
        let arguments = &tool.unwrap()["inputSchema"]["properties"];
        let text = |name: &str| arguments[name]["description"].as_str().unwrap();
        let Command::Screenshot { format, .. } = command("webview_screenshot", &json!({})).unwrap()
        else {
            panic!("a plain screenshot is a command")
        };
        assert!(text("format").starts_with(&format!("Default {format};")));
        let largest = connector_client::inspection::MCP_IMAGE_MAX_BYTES;
        assert!(text("maxBytes").contains(&format!("over {largest} bytes")));
    }

    #[tokio::test]
    async fn the_server_answers_its_own_tools_without_an_app() {
        let (directory, state) = app_state("connector-own-tools");
        let bridge = Bridge::start().unwrap();
        let call =
            async |name: &str, args: Value| call_tool(name, &args, &bridge, None, &state).await;

        let guide = call("get_setup_instructions", json!({})).await;
        let text = guide["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
        let devices = call("list_devices", json!({})).await;
        assert_eq!(
            devices["structuredContent"],
            json!({"count": 0, "devices": []})
        );
        let refused = call("list_devices", json!({"port": 9555})).await;
        assert_eq!(refused["isError"], true);
        assert_eq!(
            refused["structuredContent"]["outcome"]["error"]["code"],
            "invalid_arguments"
        );

        let batch = call(
            "batch_actions",
            json!({"stop_on_error": false, "actions": [
                {"tool": "list_devices"},
                {"tool": "clear_logs", "args": {"sauce": "ipc"}},
                {"tool": "workflow_run", "args": {}},
                {"tool": "batch_actions", "args": {"actions": []}},
            ]}),
        )
        .await;
        assert_eq!(batch["isError"], true);
        let logs = &batch["structuredContent"]["logs"];
        assert_eq!(logs[0]["result"]["count"], 0);
        for (index, code) in [
            (1, "invalid_arguments"),
            (2, "unsupported_feature"),
            (3, "unsupported_feature"),
        ] {
            let outcome = &logs[index]["outcome"];
            assert_eq!(outcome["error"]["code"], code, "{outcome}");
            assert_eq!(outcome["execution"], "not_dispatched");
        }
        let misspelt = call("batch_actions", json!({"actions": [], "sequential": true})).await;
        assert_eq!(misspelt["isError"], true);

        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn the_app_checks_protected_screenshot_arguments_itself() {
        let (directory, state) = app_state("connector-rich-screenshot");
        let bridge = Bridge::start().unwrap();
        let token = "isolated-schema-contract-token-32-bytes";
        state.workflow.set_token(Some(token.into()));
        for (mut args, valid) in [
            (json!({"source":"auto","quality":1,"maxWidth":1}), true),
            (
                json!({"source":"auto","quality":100,"maxWidth":4294967295u64,"format":"jpg"}),
                true,
            ),
            (json!({"source":"auto","quality":0}), false),
            (json!({"source":"auto","quality":1.5}), false),
            (json!({"source":"auto","quality":"50"}), false),
            (json!({"source":"auto","maxWidth":0}), false),
            (json!({"source":"auto","maxWidth":1.5}), false),
            (json!({"source":"auto","maxWidth":4294967296u64}), false),
            (json!({"source":"auto","undeclared":true}), false),
            (json!({"source":"auto","windowId":""}), false),
        ] {
            args["authToken"] = json!(token);
            let error = inspection_call("webview_screenshot", &args, &bridge, None, &state)
                .await
                .unwrap_err();
            assert_eq!(
                error["code"],
                if valid {
                    "app_unavailable"
                } else {
                    "invalid_arguments"
                }
            );
        }
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
