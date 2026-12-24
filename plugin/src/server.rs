//! External WebSocket server that MCP servers connect to.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex as StdMutex};

use connector_client::MAX_MESSAGE_BYTES;
use connector_client::outcome::{EffectStatus, ExecutionOutcome, WorkflowError};
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, SinkExt, StreamExt};
use tokio::net::{TcpListener as TokioTcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Bytes, Message};

use crate::bridge::Bridge;
use crate::handlers;
use crate::protocol::{Command, Request, Response};
use crate::state::PluginState;

/// Longest frame a reply is sent in. Clients up to 0.17.12 drop the
/// connection on a frame over 16 MiB, but accept a longer message in parts.
const FRAME_BYTES: usize = 8 << 20;

pub struct Server {
    port: u16,
    listener: StdMutex<Option<std::net::TcpListener>>,
    bridge: Bridge,
    app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
    state: PluginState,
}

fn parse_request(text: &str) -> Result<Request, Box<Response>> {
    let refused = |id: &str, code: &str, message: String| {
        Box::new(Response::not_dispatched(id.into(), code, message))
    };
    let raw: serde_json::Value = serde_json::from_str(text).map_err(|error| {
        refused(
            "unknown",
            "invalid_arguments",
            format!("Invalid request: {error}"),
        )
    })?;
    let id = raw["id"].as_str().unwrap_or("unknown").to_owned();
    // The legacy enum must not silently discard an explicit source, mask or
    // authorization request and then capture through an anonymous old path.
    if raw["type"] == "screenshot" && connector_client::inspection::is_rich_screenshot(&raw) {
        return Err(refused(
            &id,
            "invalid_arguments",
            "invalid_arguments: rich screenshot fields require type=inspection, operation=webview_screenshot and args".into(),
        ));
    }
    serde_json::from_value(raw).map_err(|error| {
        let error = error.to_string();
        // A newer client may send a command this plugin does not have.
        let code = if error.starts_with("unknown variant") {
            "capability_unavailable"
        } else {
            "invalid_arguments"
        };
        refused(&id, code, format!("Invalid request: {error}"))
    })
}

impl Server {
    pub fn new(
        bind_address: &str,
        port_plan: &connector_client::ports::PortPlan,
        bridge: Bridge,
        state: PluginState,
    ) -> Result<Self, String> {
        // Bind now and hold the socket until `run`, so the advertised port
        // cannot be taken by another process in between.
        let (listener, port) = crate::net::bind_plan(bind_address, port_plan)?;

        Ok(Self {
            port,
            listener: StdMutex::new(Some(listener)),
            bridge,
            app_handle: Arc::new(Mutex::new(None)),
            state,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set_app_handle(&self, handle: tauri::AppHandle) {
        let app_handle = self.app_handle.clone();
        tokio::spawn(async move {
            *app_handle.lock().await = Some(handle);
        });
    }

    pub async fn run(&self, bind_address: String) -> Result<(), String> {
        let addr = format!("{bind_address}:{}", self.port);
        let std_listener = self
            .listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or_else(|| "WebSocket server is already running".to_string())?;
        let listener = TokioTcpListener::from_std(std_listener).map_err(|e| e.to_string())?;

        println!("[connector][server] Listening on {addr}");

        loop {
            let (stream, peer) =
                crate::bridge::accept_next(|| listener.accept(), "[connector][server]").await;
            // MCP clients and the CLI reconnect constantly (every
            // command, health polls); log them only when asked.
            if connection_logs_enabled() {
                println!("[connector][server] Client connected: {peer}");
            }
            let client = serve_client(
                stream,
                self.bridge.clone(),
                self.app_handle.clone(),
                self.state.clone(),
            );
            tokio::spawn(async move {
                client.await;
                if connection_logs_enabled() {
                    println!("[connector][server] Client disconnected: {peer}");
                }
            });
        }
    }
}

/// Serves one client until it disconnects. Every request runs in a task of
/// its own: one that reached the app finishes even without its client, one
/// that still waits for a lease is given up.
async fn serve_client(
    stream: TcpStream,
    bridge: Bridge,
    app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
    state: PluginState,
) {
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let ws = match tokio_tungstenite::accept_async_with_config(stream, Some(limits)).await {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("[connector][server] WebSocket handshake error: {e}");
            return;
        }
    };

    let (ws_tx, mut ws_rx) = ws.split();
    let ws_tx = Arc::new(Mutex::new(ws_tx));
    let (_connected, client) = watch::channel(());

    while let Some(Ok(msg)) = ws_rx.next().await {
        let Message::Text(text) = msg else { continue };

        let request = match parse_request(&text) {
            Ok(r) => r,
            Err(resp) => {
                let _ = send_response(&ws_tx, *resp).await;
                continue;
            }
        };

        let bridge = bridge.clone();
        let app_handle = app_handle.clone();
        let ws_tx = ws_tx.clone();
        let state = state.clone();
        let work = async move {
            // Clone the handle out so the lock is not held across command
            // execution — concurrent commands (e.g. parallel batches) must
            // not serialize on it.
            let app = app_handle.lock().await.clone();
            let id = request.id.clone();
            let command =
                handle_command(request.id, request.command, &bridge, app.as_ref(), &state);
            let _ = send_response(&ws_tx, answer(id, command).await).await;
        };
        tokio::spawn(crate::workflow::resources::for_client(client.clone(), work));
    }
}

/// The error of a command that panicked.
fn crash(code: &str) -> WorkflowError {
    let message =
        "The command crashed, which is a bug in the connector. The app's stderr says where";
    WorkflowError::new(code, "executing", message)
}

/// The answer to a command. One that panics gets one too, because its client
/// would wait until its own timeout.
async fn answer(id: String, command: BoxFuture<'_, Response>) -> Response {
    let answer = AssertUnwindSafe(command).catch_unwind().await;
    answer.unwrap_or_else(|_| {
        Response::error(id, serde_json::json!(crash("outcome_unknown")).to_string())
    })
}

/// The tool a WebSocket command belongs to. Window commands have no tool of
/// their own (`manage_window` covers them) and keep their name.
fn tool_name(command: &str) -> &str {
    match command {
        "execute_js" => "webview_execute_js",
        "screenshot" => "webview_screenshot",
        "dom_snapshot" => "webview_dom_snapshot",
        "find_element" => "webview_find_element",
        "get_styles" => "webview_get_styles",
        "get_pointed_element" => "webview_get_pointed_element",
        "interact" => "webview_interact",
        "keyboard" => "webview_keyboard",
        "wait_for" => "webview_wait_for",
        "locator" => "webview_locator",
        "search_snapshot" => "webview_search_snapshot",
        "backend_state" => "ipc_get_backend_state",
        "console_logs" => "read_logs",
        other => other,
    }
}

/// Builds a future on the heap. Without optimization a function keeps room on
/// its stack for every future it builds, in every arm of a `match`, and for
/// each copy it passes on. Commands nest, the worker threads that run them
/// have 2 MiB, and an overflow aborts the app. So a future is built in a frame
/// that is gone before it runs, and only a pointer is passed on.
#[inline(never)]
pub(crate) fn boxed<'a, F>(build: impl FnOnce() -> F) -> BoxFuture<'a, F::Output>
where
    F: Future + Send + 'a,
{
    Box::pin(build())
}

pub(crate) fn handle_command<'a>(
    id: String,
    command: Command,
    bridge: &'a Bridge,
    app: Option<&'a tauri::AppHandle>,
    state: &'a PluginState,
) -> BoxFuture<'a, Response> {
    boxed(|| route_command(id, command, bridge, app, state))
}

/// The arguments of a command. The default window is `main`. In an app that has
/// no such window the command is for its only page, and then its lease, the
/// cached page and the log filters must go by that page's label too.
async fn arguments(
    command: &mut Command,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
) -> serde_json::Result<serde_json::Value> {
    let mut args = serde_json::to_value(&*command)?;
    if args["window_id"] == "main"
        && let Some(window) = bridge.window_instead_of_main(app).await
    {
        args["window_id"] = window.into();
        *command = serde_json::from_value(args.clone())?;
    }
    Ok(args)
}

async fn route_command(
    id: String,
    mut command: Command,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    if let Command::SelectElement { args } = command {
        let mut args = args;
        if let Some(fields) = args.as_object_mut()
            && let Some(window) = fields.remove("window_id")
        {
            if fields
                .get("windowId")
                .is_some_and(|existing| existing != &window)
            {
                return Response::error(id,serde_json::json!({"code":"invalid_arguments","message":"window aliases conflict"}).to_string());
            }
            fields.insert("windowId".into(), window);
        }
        return boxed(|| {
            crate::mcp_tools::inspection_response(
                &id,
                "webview_select_element",
                &args,
                bridge,
                app,
                state,
            )
        })
        .await;
    }
    if let Command::Inspection { operation, args } = command {
        return boxed(|| {
            crate::mcp_tools::inspection_response(&id, &operation, &args, bridge, app, state)
        })
        .await;
    }
    if let Command::Workflow { operation, args } = command {
        return match boxed(|| crate::workflow::call(&operation, &args, bridge, app, state)).await {
            Ok(report) => Response::success(id, report),
            Err(error) => Response::error(id, error.to_string()),
        };
    }
    if let Command::Resources {
        action,
        request_id,
        all,
    } = &command
    {
        // Never leased: releasing must work while the scopes are quarantined.
        return crate::handlers::resources(
            &id,
            action.as_deref(),
            request_id.as_deref(),
            all.unwrap_or(false),
            state,
        );
    }
    let args = match arguments(&mut command, bridge, app).await {
        Ok(args) => args,
        Err(error) => return Response::not_dispatched(id, "invalid_arguments", error.to_string()),
    };
    let tool = tool_name(
        args.get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default(),
    );
    if let Some(message) = crate::handlers::preflight_error(tool, &args) {
        return Response::not_dispatched(id, "invalid_arguments", message);
    }
    let work = boxed(|| handle_command_unleased(id.clone(), command, bridge, app, state));
    run_leased(id, tool, &args, state, work).await
}

/// Runs `work`, the command that belongs to `tool`, under the lease it needs.
async fn run_leased(
    id: String,
    tool: &str,
    args: &serde_json::Value,
    state: &PluginState,
    work: BoxFuture<'_, Response>,
) -> Response {
    let lease = match crate::workflow::resources::acquire(state, tool, args).await {
        Ok(lease) => lease,
        Err(error) => return Response::rejected(id, &error),
    };
    let outcome = match AssertUnwindSafe(work).catch_unwind().await {
        Ok(response) => response.into_outcome(tool),
        Err(_) => {
            let uses = crate::workflow::resources::tool_resources(tool, args);
            if !uses.exclusive.is_empty() {
                ExecutionOutcome::unknown(crash("outcome_unknown"))
            } else if !uses.shared.is_empty() {
                ExecutionOutcome::failed(crash("execution_failed"), EffectStatus::None)
            } else {
                // It may have changed something that needs no lease, like a log.
                ExecutionOutcome::failed(crash("execution_failed"), EffectStatus::Possible)
            }
        }
    };
    let response = Response::with_outcome(id, outcome);
    if response.requires_quarantine() {
        lease.quarantine_response("outcome_unknown", &response);
    }
    response
}

async fn handle_command_unleased(
    id: String,
    command: Command,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    match command {
        Command::Workflow { .. } | Command::Inspection { .. } => {
            unreachable!("lifecycle commands are routed before legacy dispatch")
        }
        Command::Ping => Response::success(id, serde_json::json!("pong")),

        // JS Execution
        Command::ExecuteJs {
            script,
            window_id,
            timeout_ms,
            read_only,
        } => {
            boxed(|| handlers::execute_js(&id, &script, &window_id, timeout_ms, read_only, bridge))
                .await
        }
        Command::Resources {
            action,
            request_id,
            all,
        } => handlers::resources(
            &id,
            action.as_deref(),
            request_id.as_deref(),
            all.unwrap_or(false),
            state,
        ),
        Command::BridgeStatus => Response::success(id, boxed(|| bridge.status()).await),

        // Screenshot
        Command::Screenshot {
            format,
            quality,
            max_width,
            window_id,
            save,
            output_dir,
            name_hint,
            overwrite,
            selector,
            annotate,
            max_bytes,
        } => {
            boxed(|| {
                crate::screenshot::legacy::screenshot(
                    &id,
                    &format,
                    quality,
                    max_width,
                    &window_id,
                    bridge,
                    app,
                    state,
                    save.unwrap_or(false),
                    output_dir.as_deref(),
                    name_hint.as_deref(),
                    overwrite.unwrap_or(false),
                    selector.as_deref(),
                    annotate.unwrap_or(false),
                    max_bytes,
                )
            })
            .await
        }

        // DOM
        Command::DomSnapshot {
            mode,
            snapshot_type,
            selector,
            max_depth,
            max_elements,
            max_tokens,
            no_split,
            react_enrich,
            follow_portals,
            shadow_dom,
            include_refs,
            time_budget_ms,
            window_id,
        } => {
            let mode = mode.or(snapshot_type).unwrap_or_else(|| "ai".to_string());
            let mt = if no_split.unwrap_or(false) {
                Some(0)
            } else {
                max_tokens.or(Some(4000))
            };
            boxed(|| {
                handlers::dom_snapshot(
                    &id,
                    &mode,
                    selector.as_deref(),
                    max_depth,
                    max_elements,
                    mt,
                    react_enrich.unwrap_or(true),
                    follow_portals.unwrap_or(true),
                    shadow_dom.unwrap_or(false),
                    include_refs.unwrap_or(true),
                    time_budget_ms,
                    &window_id,
                    bridge,
                    state,
                )
            })
            .await
        }
        Command::GetCachedDom {
            max_chars,
            include_html,
            window_id,
        } => {
            boxed(|| {
                handlers::get_cached_dom(
                    &id,
                    &window_id,
                    max_chars,
                    include_html.unwrap_or(false),
                    bridge,
                    state,
                )
            })
            .await
        }

        // Element Operations
        Command::FindElement {
            selector,
            strategy,
            target,
            limit,
            window_id,
        } => {
            boxed(|| {
                handlers::find_element(
                    &id,
                    &selector,
                    &strategy,
                    target.as_deref(),
                    limit,
                    &window_id,
                    bridge,
                    state,
                )
            })
            .await
        }
        Command::GetStyles {
            selector,
            properties,
            window_id,
        } => {
            boxed(|| {
                handlers::get_styles(
                    &id,
                    &selector,
                    properties.as_deref(),
                    &window_id,
                    bridge,
                    state,
                )
            })
            .await
        }
        Command::SelectElement { .. } => {
            unreachable!("picker alias is routed before legacy dispatch")
        }
        Command::GetPointedElement { .. } => {
            boxed(|| handlers::get_pointed_element(&id, state)).await
        }

        // Interaction
        Command::Interact {
            action,
            selector,
            strategy,
            x,
            y,
            direction,
            distance,
            value,
            target_selector,
            target_x,
            target_y,
            steps,
            duration_ms,
            drag_strategy,
            window_id,
        } => {
            if action == "drag" {
                boxed(|| {
                    handlers::drag(
                        &id,
                        selector.as_deref(),
                        &strategy,
                        x,
                        y,
                        target_selector.as_deref(),
                        target_x,
                        target_y,
                        steps.unwrap_or(10),
                        duration_ms.unwrap_or(300),
                        drag_strategy.as_deref().unwrap_or("auto"),
                        &window_id,
                        bridge,
                        state,
                    )
                })
                .await
            } else {
                boxed(|| {
                    handlers::interact(
                        &id,
                        &action,
                        selector.as_deref(),
                        &strategy,
                        x,
                        y,
                        direction.as_deref(),
                        distance,
                        value.as_deref(),
                        &window_id,
                        bridge,
                        state,
                    )
                })
                .await
            }
        }
        Command::Keyboard {
            action,
            selector,
            text,
            key,
            modifiers,
            window_id,
        } => {
            boxed(|| {
                handlers::keyboard(
                    &id,
                    &action,
                    selector.as_deref(),
                    text.as_deref(),
                    key.as_deref(),
                    modifiers.as_deref(),
                    &window_id,
                    bridge,
                    state,
                )
            })
            .await
        }
        Command::WaitFor {
            selector,
            strategy,
            text,
            url,
            load_state,
            function,
            state: selector_state,
            timeout,
            window_id,
        } => {
            boxed(|| {
                handlers::wait_for(
                    &id,
                    selector.as_deref(),
                    &strategy,
                    text.as_deref(),
                    url.as_deref(),
                    load_state.as_deref(),
                    function.as_deref(),
                    selector_state.as_deref(),
                    timeout,
                    &window_id,
                    bridge,
                    state,
                )
            })
            .await
        }
        Command::Locator {
            role,
            text,
            label,
            placeholder,
            alt,
            title,
            test_id,
            name,
            exact,
            first,
            last,
            nth,
            action,
            value,
            window_id,
        } => {
            boxed(|| {
                handlers::locator(
                    &id,
                    role.as_deref(),
                    text.as_deref(),
                    label.as_deref(),
                    placeholder.as_deref(),
                    alt.as_deref(),
                    title.as_deref(),
                    test_id.as_deref(),
                    name.as_deref(),
                    exact.unwrap_or(false),
                    first.unwrap_or(false),
                    last.unwrap_or(false),
                    nth,
                    action.as_deref(),
                    value.as_deref(),
                    &window_id,
                    bridge,
                )
            })
            .await
        }

        // Window Management
        Command::WindowList => boxed(|| handlers::window_list(&id, app)).await,
        Command::WindowInfo { window_id } => {
            boxed(|| handlers::window_info(&id, &window_id, app)).await
        }
        Command::WindowFocus { window_id } => {
            boxed(|| handlers::window_focus(&id, &window_id, app)).await
        }
        Command::WindowResize {
            window_id,
            width,
            height,
        } => boxed(|| handlers::window_resize(&id, &window_id, width, height, app)).await,

        // IPC
        Command::BackendState => boxed(|| handlers::backend_state(&id, app)).await,
        Command::IpcExecuteCommand {
            command,
            args,
            window_id,
            timeout_ms,
        } => {
            boxed(|| {
                handlers::ipc_execute_command(
                    &id,
                    &command,
                    args.as_ref(),
                    &window_id,
                    timeout_ms,
                    bridge,
                )
            })
            .await
        }
        Command::IpcMonitor { action, window_id } => {
            boxed(|| handlers::ipc_monitor(&id, &action, &window_id, state, bridge)).await
        }
        Command::IpcGetCaptured {
            filter,
            pattern,
            limit,
            since,
            since_mark,
        } => {
            boxed(|| {
                handlers::ipc_get_captured(
                    &id,
                    filter.as_deref(),
                    pattern.as_deref(),
                    limit,
                    since,
                    since_mark.as_deref(),
                    state,
                )
            })
            .await
        }
        Command::IpcEmitEvent {
            event_name,
            payload,
        } => boxed(|| handlers::ipc_emit_event(&id, &event_name, payload.as_ref(), app)).await,

        // Logs
        Command::ConsoleLogs {
            lines,
            filter,
            level,
            pattern,
            since_mark,
            window_id,
        } => {
            boxed(|| {
                handlers::console_logs(
                    &id,
                    lines,
                    filter.as_deref(),
                    pattern.as_deref(),
                    level.as_deref(),
                    since_mark.as_deref(),
                    &window_id,
                    bridge,
                    state,
                )
            })
            .await
        }
        Command::ClearLogs { source } => {
            boxed(|| handlers::clear_logs(&id, &source, bridge, state)).await
        }
        Command::ReadLogFile {
            source,
            lines,
            level,
            pattern,
            since,
            window_id,
            since_mark,
            previous,
        } => {
            boxed(|| {
                handlers::read_log_file(
                    &id,
                    &source,
                    lines,
                    level.as_deref(),
                    pattern.as_deref(),
                    since,
                    since_mark.as_deref(),
                    previous.unwrap_or(false),
                    window_id.as_deref(),
                    state,
                )
            })
            .await
        }

        // Event Capture
        Command::IpcListen {
            action,
            events,
            window_id,
        } => {
            boxed(|| {
                handlers::ipc_listen(
                    &id,
                    &action,
                    events.as_deref(),
                    window_id.as_deref(),
                    app,
                    state,
                    bridge,
                )
            })
            .await
        }
        Command::EventGetCaptured {
            event,
            pattern,
            limit,
            since,
            since_mark,
        } => {
            boxed(|| {
                handlers::event_get_captured(
                    &id,
                    event.as_deref(),
                    pattern.as_deref(),
                    limit,
                    since,
                    since_mark.as_deref(),
                    state,
                )
            })
            .await
        }

        Command::RuntimeGetCaptured {
            kind,
            level,
            pattern,
            since,
            since_mark,
            limit,
            window_id,
        } => {
            boxed(|| {
                handlers::runtime_get_captured(
                    &id,
                    kind.as_deref(),
                    level.as_deref(),
                    pattern.as_deref(),
                    since,
                    since_mark.as_deref(),
                    limit,
                    window_id.as_deref(),
                    state,
                )
            })
            .await
        }

        Command::ArtifactList { kind, limit } => {
            boxed(|| crate::artifacts::artifact_list(&id, kind.as_deref(), limit, state)).await
        }
        Command::ArtifactRead { artifact } => {
            boxed(|| crate::artifacts::artifact_read(&id, &artifact, state)).await
        }
        Command::ArtifactCompare {
            before,
            after,
            threshold,
        } => {
            boxed(|| crate::artifacts::artifact_compare(&id, &before, &after, threshold, state))
                .await
        }
        Command::ArtifactPrune {
            keep,
            kind,
            delete_files,
        } => {
            boxed(|| {
                crate::artifacts::artifact_prune(&id, keep, kind.as_deref(), delete_files, state)
            })
            .await
        }

        Command::DebugMark { label } => {
            boxed(|| handlers::debug_mark(&id, label.as_deref(), state)).await
        }
        Command::DebugSnapshot {
            window_id,
            include_dom,
            include_screenshot,
            include_logs,
            include_ipc,
            include_events,
            include_runtime,
            since,
            since_mark,
            max_tokens,
            screenshot_name_hint,
        } => {
            boxed(|| {
                handlers::debug_snapshot(
                    &id,
                    &window_id,
                    include_dom,
                    include_screenshot,
                    include_logs,
                    include_ipc,
                    include_events,
                    include_runtime,
                    since,
                    since_mark.as_deref(),
                    max_tokens,
                    screenshot_name_hint.as_deref(),
                    bridge,
                    app,
                    state,
                )
            })
            .await
        }
        Command::WebviewActAndVerify {
            action,
            selector,
            text,
            key,
            target_selector,
            wait_for_selector,
            wait_for_text,
            timeout,
            verify_dom,
            verify_screenshot,
            include_logs,
            include_ipc,
            include_runtime,
            window_id,
        } => {
            boxed(|| {
                handlers::webview_act_and_verify(
                    &id,
                    &action,
                    selector.as_deref(),
                    text.as_deref(),
                    key.as_deref(),
                    target_selector.as_deref(),
                    wait_for_selector.as_deref(),
                    wait_for_text.as_deref(),
                    timeout,
                    verify_dom,
                    verify_screenshot,
                    include_logs,
                    include_ipc,
                    include_runtime,
                    &window_id,
                    bridge,
                    app,
                    state,
                )
            })
            .await
        }

        // Search
        Command::SearchSnapshot {
            pattern,
            context,
            mode,
            fresh,
            window_id,
        } => {
            boxed(|| {
                handlers::search_snapshot(
                    &id,
                    &pattern,
                    context,
                    &mode,
                    fresh.unwrap_or(false),
                    &window_id,
                    state,
                    bridge,
                )
            })
            .await
        }
    }
}

async fn send_response<S>(ws_tx: &Arc<Mutex<S>>, response: Response) -> Result<(), String>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let text = reply_text(response, MAX_MESSAGE_BYTES).map_err(|e| e.to_string())?;
    let mut tx = ws_tx.lock().await;
    for part in message_parts(text) {
        tx.feed(part).await.map_err(|e| e.to_string())?;
    }
    tx.flush().await.map_err(|e| e.to_string())
}

/// The reply as JSON. One over `limit` would make the client drop the
/// connection, with every other request on it, so a short error replaces it.
fn reply_text(response: Response, limit: usize) -> serde_json::Result<String> {
    let text = serde_json::to_string(&response)?;
    if text.len() <= limit {
        return Ok(text);
    }
    let message = format!(
        "The reply is {} MiB, over the {} MiB limit. Ask for less: a selector, a lower limit, maxTokens or maxWidth, or save to a file",
        text.len().div_ceil(1 << 20),
        limit >> 20
    );
    drop(text);
    let error = WorkflowError::new("response_too_large", "responding", message);
    let reply = match response.outcome {
        // The command has run, so what it did stays as reported.
        Some(mut outcome) => {
            outcome.data = serde_json::Value::Null;
            outcome.error = Some(error);
            Response::outcome_error(response.id, outcome)
        }
        None => Response::error(response.id, serde_json::json!(error).to_string()),
    };
    serde_json::to_string(&reply)
}

/// One text message in frames of at most [`FRAME_BYTES`].
fn message_parts(text: String) -> Vec<Message> {
    if text.len() <= FRAME_BYTES {
        return vec![Message::Text(text.into())];
    }
    let text = Bytes::from(text);
    let starts = (0..text.len()).step_by(FRAME_BYTES);
    starts
        .map(|start| {
            let end = text.len().min(start + FRAME_BYTES);
            let kind = if start == 0 {
                Data::Text
            } else {
                Data::Continue
            };
            let part = Frame::message(
                text.slice(start..end),
                OpCode::Data(kind),
                end == text.len(),
            );
            Message::Frame(part)
        })
        .collect()
}

/// Per-connection logging is opt-in with `TAURI_CONNECTOR_VERBOSE=1`.
pub(crate) fn connection_logs_enabled() -> bool {
    verbose_flag(std::env::var("TAURI_CONNECTOR_VERBOSE").ok().as_deref())
}

fn verbose_flag(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some(v) if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

#[cfg(test)]
mod envelope_tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn connection_logs_are_quiet_unless_verbose() {
        assert!(!verbose_flag(None));
        assert!(!verbose_flag(Some("")));
        assert!(!verbose_flag(Some("0")));
        assert!(!verbose_flag(Some("false")));
        assert!(verbose_flag(Some("1")));
        assert!(verbose_flag(Some("true")));
    }

    #[test]
    fn a_request_that_does_not_parse_is_refused_with_a_code() {
        for (text, id, code) in [
            ("{", "unknown", "invalid_arguments"),
            (
                r#"{"id":"r1","type":"interact"}"#,
                "r1",
                "invalid_arguments",
            ),
            (
                r#"{"id":"r2","type":"window_info","window_id":7}"#,
                "r2",
                "invalid_arguments",
            ),
            (
                r#"{"id":"r3","type":"added_later"}"#,
                "r3",
                "capability_unavailable",
            ),
        ] {
            let refused = parse_request(text).expect_err(text);
            let wire = serde_json::to_value(&refused).unwrap();
            assert_eq!(wire["id"], id, "{text}");
            // Released clients look for these words.
            let error = wire["error"].as_str().unwrap();
            assert!(error.starts_with("Invalid request: "), "{error}");
            assert_eq!(wire["outcome"]["error"]["code"], code, "{text}");
            assert_eq!(wire["outcome"]["execution"], "not_dispatched", "{text}");
        }
    }

    #[test]
    fn a_reply_over_the_limit_becomes_a_short_error_that_keeps_the_effect() {
        use connector_client::outcome::{EffectStatus, ExecutionOutcome};
        let outcome = |size: usize| {
            let data = json!({"text": "x".repeat(size)});
            let mut outcome = ExecutionOutcome::completed(data, EffectStatus::Confirmed);
            outcome.dispatch = json!({"requestId": "page-1"});
            outcome
        };
        let whole = Response::with_outcome("r1".into(), outcome(4000));
        let whole = serde_json::to_string(&whole).unwrap();
        let sent = |limit| {
            let response = Response::with_outcome("r1".into(), outcome(4000));
            reply_text(response, limit).unwrap()
        };
        assert_eq!(sent(whole.len()), whole, "the limit counts the whole reply");
        let short = sent(whole.len() - 1);
        assert!(short.len() < 1000, "{short}");
        let short: Value = serde_json::from_str(&short).unwrap();
        assert_eq!(short["id"], "r1");
        assert!(short["error"].as_str().unwrap().contains("Ask for less"));
        assert_eq!(short["outcome"]["error"]["code"], "response_too_large");
        assert_eq!(short["outcome"]["execution"], "completed");
        assert_eq!(short["outcome"]["effect"], "confirmed");
        assert_eq!(short["outcome"]["dispatch"]["requestId"], "page-1");

        // An inspection reply has no outcome; its error text is the report.
        let report = Response::success("r2".into(), json!("x".repeat(4000)));
        let short: Value = serde_json::from_str(&reply_text(report, 1000).unwrap()).unwrap();
        assert!(short.get("outcome").is_none(), "{short}");
        let report: Value = serde_json::from_str(short["error"].as_str().unwrap()).unwrap();
        assert_eq!(report["code"], "response_too_large");
    }

    #[test]
    fn a_long_reply_is_split_into_frames_that_released_clients_accept() {
        // The second frame starts in the middle of a character.
        let text = format!("x{}", "\u{e9}".repeat(FRAME_BYTES - 1));
        let parts = message_parts(text.clone());
        let mut joined = Vec::new();
        let mut kinds = Vec::new();
        for part in &parts {
            let Message::Frame(frame) = part else {
                panic!("a long message is sent in parts")
            };
            assert!(frame.payload().len() <= FRAME_BYTES);
            joined.extend_from_slice(frame.payload());
            kinds.push((frame.header().opcode, frame.header().is_final));
        }
        assert_eq!(joined, text.as_bytes());
        assert_eq!(
            kinds,
            [
                (OpCode::Data(Data::Text), false),
                (OpCode::Data(Data::Continue), true)
            ]
        );
        assert!(matches!(
            message_parts("short".into()).as_slice(),
            [Message::Text(_)]
        ));
    }

    #[test]
    fn rich_privacy_or_source_fields_cannot_be_discarded_by_legacy_ws_parsing() {
        for field in [
            "source",
            "target",
            "redaction",
            "allowWindowPreparation",
            "includeImage",
            "authToken",
            "timeoutMs",
        ] {
            for value in [json!("webview_native"), Value::Null] {
                let mut raw = json!({"id":"requested-image","type":"screenshot"});
                raw[field] = value;
                let failure = parse_request(&raw.to_string())
                    .expect_err("rich request must not reach legacy screenshot dispatch");
                assert_eq!(failure.id, "requested-image");
                let crate::protocol::ResponsePayload::Error { error } = failure.payload else {
                    panic!("expected rejected response")
                };
                assert!(error.contains("inspection"));
            }
        }
        assert!(matches!(
            parse_request(r##"{"id":"legacy","type":"screenshot","selector":"#button"}"##)
                .unwrap()
                .command,
            Command::Screenshot { .. }
        ));
        assert!(matches!(parse_request(r#"{"id":"rich","type":"inspection","operation":"webview_screenshot","args":{"source":"webview_native"}}"#).unwrap().command, Command::Inspection { .. }));
    }
}

#[cfg(test)]
mod workflow_adapter_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn embedded_and_websocket_share_capabilities_auth_and_resource_boundary() {
        let directory =
            std::env::temp_dir().join(format!("connector-adapters-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = PluginState::new(directory.clone()).unwrap();
        state
            .workflow
            .set_token(Some("isolated-test-workflow-token-32-bytes".into()));
        let bridge = Bridge::start().unwrap();

        let response = handle_command(
            "ws".into(),
            Command::Workflow {
                operation: "workflow_capabilities".into(),
                args: json!({}),
            },
            &bridge,
            None,
            &state,
        )
        .await;
        let crate::protocol::ResponsePayload::Success { result } = response.payload else {
            panic!("capabilities failed");
        };
        let embedded =
            crate::mcp_tools::call_tool("workflow_capabilities", &json!({}), &bridge, None, &state)
                .await;
        assert_eq!(embedded["structuredContent"], result);
        assert_eq!(result["journal"]["privateStorage"], cfg!(unix));

        let denied = handle_command(
            "ws".into(),
            Command::Workflow {
                operation: "workflow_run".into(),
                args: json!({"spec":{}}),
            },
            &bridge,
            None,
            &state,
        )
        .await;
        let crate::protocol::ResponsePayload::Error { error } = denied.payload else {
            panic!("unauthorized workflow accepted");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&error).unwrap()["code"],
            "unauthorized"
        );
        let embedded =
            crate::mcp_tools::call_tool("workflow_run", &json!({"spec":{}}), &bridge, None, &state)
                .await;
        assert_eq!(embedded["isError"], true);
        assert_eq!(embedded["structuredContent"]["code"], "unauthorized");

        let lease = state
            .workflow
            .resources
            .try_acquire(vec!["ui".into(), "backend".into()])
            .unwrap();
        lease.quarantine("outcome_unknown");
        let command: Command = serde_json::from_value(
            json!({"type":"interact","action":"click","selector":"#isolated"}),
        )
        .unwrap();
        let blocked = handle_command("ws".into(), command, &bridge, None, &state).await;
        let blocked = serde_json::to_value(blocked.outcome.unwrap()).unwrap();
        assert_eq!(blocked["error"]["code"], "resource_busy");
        assert_eq!(blocked["execution"], "not_dispatched");
        assert_eq!(blocked["effect"], "none");
        let embedded = crate::mcp_tools::call_tool(
            "webview_interact",
            &json!({"action":"click","selector":"#isolated"}),
            &bridge,
            None,
            &state,
        )
        .await;
        assert_eq!(
            embedded["structuredContent"]["outcome"]["execution"],
            "not_dispatched"
        );
        assert_eq!(
            embedded["structuredContent"]["outcome"]["error"]["code"],
            "resource_busy"
        );
        assert_eq!(embedded["structuredContent"]["outcome"]["effect"], "none");
        assert_eq!(bridge.runtime_diagnostics()["installAttempts"], 0);
        assert_eq!(bridge.runtime_diagnostics()["commandBytesSent"], 0);
        drop(lease);
        // Both entry points must leave the original quarantine intact.
        let Err(conflict) = state
            .workflow
            .resources
            .try_acquire(vec!["ui/window/main".into()])
        else {
            panic!("A rejected adapter call released unknown-write quarantine");
        };
        assert_eq!(conflict["code"], "resource_busy");
        assert_eq!(conflict["quarantined"], true);
        assert_eq!(state.workflow.resources.quarantined(), 1);
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[tokio::test]
    async fn inspection_and_workflow_errors_are_reports_without_an_outcome() {
        // Clients up to 0.17.12 wrap an error that comes with an outcome, and
        // then miss the `code` that their retries and fallbacks depend on.
        let directory =
            std::env::temp_dir().join(format!("connector-reports-{}", uuid::Uuid::new_v4()));
        let state = PluginState::new(directory.clone()).unwrap();
        let bridge = Bridge::start().unwrap();
        for command in [
            json!({"type":"inspection","operation":"webview_screenshot","args":{}}),
            json!({"type":"inspection","operation":"ipc_capture","args":{}}),
            json!({"type":"inspection","operation":"unknown","args":{}}),
            json!({"type":"select_element","action":"start"}),
            json!({"type":"select_element","windowId":"a","window_id":"b"}),
            json!({"type":"workflow","operation":"workflow_run","args":{"spec":{}}}),
            json!({"type":"workflow","operation":"workflow_get","args":{"runId":"r"}}),
        ] {
            let parsed: Command = serde_json::from_value(command.clone()).unwrap();
            let response = handle_command("ws".into(), parsed, &bridge, None, &state).await;
            let wire: serde_json::Value =
                serde_json::from_str(&reply_text(response, MAX_MESSAGE_BYTES).unwrap()).unwrap();
            assert!(wire.get("outcome").is_none(), "{command}: {wire}");
            let report: serde_json::Value =
                serde_json::from_str(wire["error"].as_str().unwrap()).unwrap();
            assert!(report["code"].is_string(), "{command}: {report}");
        }
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn picker_inspection_alias_and_embedded_mcp_share_validation_and_authorization() {
        let directory =
            std::env::temp_dir().join(format!("inspection-adapters-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let state = PluginState::new(directory.clone()).unwrap();
        let token = "isolated-picker-adapter-token-32-bytes";
        state.workflow.set_token(Some(token.into()));
        let bridge = Bridge::start().unwrap();
        for (args, expected) in [
            (json!({"action":"get","pickerId":"unknown"}), "unauthorized"),
            (
                json!({"action":"get","pickerId":"unknown","authToken":token,"windowId":"other"}),
                "invalid_arguments",
            ),
            (
                json!({"action":"get","pickerId":"unknown","authToken":token}),
                "picker_not_found",
            ),
        ] {
            let direct = handle_command(
                "ws".into(),
                Command::Inspection {
                    operation: "webview_select_element".into(),
                    args: args.clone(),
                },
                &bridge,
                None,
                &state,
            )
            .await;
            let crate::protocol::ResponsePayload::Error { error } = direct.payload else {
                panic!("invalid picker request succeeded")
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&error).unwrap()["code"],
                expected
            );
            let embedded =
                crate::mcp_tools::call_tool("webview_select_element", &args, &bridge, None, &state)
                    .await;
            assert_eq!(embedded["isError"], true);
            assert_eq!(embedded["structuredContent"]["code"], expected);
            let mut alias = args;
            alias["type"] = json!("select_element");
            let alias = serde_json::from_value::<Command>(alias).unwrap();
            let alias = handle_command("alias".into(), alias, &bridge, None, &state).await;
            let crate::protocol::ResponsePayload::Error { error } = alias.payload else {
                panic!("picker alias accepted invalid request")
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&error).unwrap()["code"],
                expected
            );
        }
        for operation in [
            "app_identity",
            "runtime_health",
            "ipc_capture",
            "ipc_query",
            "artifact_read",
            "webview_screenshot",
        ] {
            let denied = handle_command(
                "auth".into(),
                Command::Inspection {
                    operation: operation.into(),
                    args: json!({}),
                },
                &bridge,
                None,
                &state,
            )
            .await;
            let crate::protocol::ResponsePayload::Error { error } = denied.payload else {
                panic!("inspection auth bypass")
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&error).unwrap()["code"],
                "unauthorized"
            );
        }
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod lease_release_tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    pub(super) fn isolated_state() -> PluginState {
        let directory =
            std::env::temp_dir().join(format!("connector-leases-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        PluginState::new(directory).unwrap()
    }

    pub(super) async fn next_page_command(rx: &mut UnboundedReceiver<String>) -> serde_json::Value {
        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("command was not dispatched to the page")
            .unwrap();
        serde_json::from_str(&message).unwrap()
    }

    /// Dispatch `command`, answer each page request with `reply(id)` and
    /// return the reply as the client sees it.
    async fn run_against_page(
        command: serde_json::Value,
        reply: impl Fn(&serde_json::Value) -> serde_json::Value,
        state: &PluginState,
    ) -> serde_json::Value {
        let (bridge, mut rx) = crate::bridge::test_queued_bridge().await;
        let command: Command = serde_json::from_value(command).unwrap();
        let call = handle_command("ws".into(), command, &bridge, None, state);
        tokio::pin!(call);
        loop {
            tokio::select! {
                response = &mut call => return serde_json::to_value(response).unwrap(),
                request = next_page_command(&mut rx) => {
                    crate::bridge::test_page_message(&bridge, reply(&request["id"])).await;
                }
            }
        }
    }

    fn assert_released(state: &PluginState) {
        assert_eq!(state.workflow.resources.quarantined(), 0);
        state
            .workflow
            .resources
            .try_acquire(vec!["backend".into(), "ui".into()])
            .expect("the next exclusive command must not be resource_busy");
    }

    #[tokio::test]
    async fn rejected_script_without_page_effects_releases_its_lease() {
        let state = isolated_state();
        let script = r#"(async () => { const r = undefined; r.querySelectorAll("x") })()"#;
        let reply = run_against_page(
            json!({"type":"execute_js","script":script}),
            |id| json!({"id": id, "error": "TypeError: undefined is not an object", "effect": "none"}),
            &state,
        )
        .await;
        assert_eq!(reply["outcome"]["error"]["code"], "execution_failed");
        assert_eq!(reply["outcome"]["effect"], "none");
        assert_released(&state);

        // The reported follow-up: the next eval runs instead of resource_busy.
        let reply = run_against_page(
            json!({"type":"execute_js","script":"1 + 1"}),
            |id| json!({"id": id, "result": 2}),
            &state,
        )
        .await;
        assert_eq!(reply["outcome"]["execution"], "completed", "{reply}");
        assert_eq!(reply["result"], 2);
    }

    #[tokio::test]
    async fn a_command_that_panics_is_answered_and_isolates_only_a_write() {
        async fn bug() -> Response {
            panic!("a bug in a command")
        }
        for (tool, execution, effect, quarantined) in [
            ("webview_interact", "outcome_unknown", "possible", 1),
            ("webview_dom_snapshot", "failed", "none", 0),
            ("clear_logs", "failed", "possible", 0),
        ] {
            let state = isolated_state();
            let response = run_leased("1".into(), tool, &json!({}), &state, boxed(bug)).await;
            let reply = serde_json::to_value(response).unwrap();
            assert_eq!(reply["id"], "1");
            assert_eq!(reply["outcome"]["execution"], execution, "{reply}");
            assert_eq!(reply["outcome"]["effect"], effect, "{reply}");
            assert_eq!(
                state.workflow.resources.quarantined(),
                quarantined,
                "{tool}"
            );
        }
        // A command without a lease here, such as a workflow or a screenshot.
        let reply = serde_json::to_value(answer("2".into(), boxed(bug)).await).unwrap();
        assert_eq!(reply["id"], "2");
        let report: serde_json::Value =
            serde_json::from_str(reply["error"].as_str().unwrap()).unwrap();
        assert_eq!(report["code"], "outcome_unknown");
    }

    #[tokio::test]
    async fn commands_run_without_a_usable_workflow_journal() {
        let state = isolated_state();
        state.workflow.disable_storage();
        let reply = run_against_page(
            json!({"type":"execute_js","script":"1 + 1"}),
            |id| json!({"id": id, "result": 2}),
            &state,
        )
        .await;
        assert_eq!(reply["result"], 2, "{reply}");
    }

    #[tokio::test]
    async fn a_definite_failure_releases_its_lease_even_if_it_may_have_written() {
        for (command, report) in [
            (
                json!({"type":"execute_js","script":"writeThenThrow()"}),
                Some("possible"),
            ),
            (
                json!({"type":"execute_js","script":"writeThenThrow()"}),
                None,
            ),
            (
                json!({"type":"interact","action":"click","selector":"#save"}),
                None,
            ),
        ] {
            let state = isolated_state();
            let reply = run_against_page(
                command.clone(),
                |id| {
                    let mut message = json!({"id": id, "error": "Error: after write"});
                    if let Some(report) = report {
                        message["effect"] = json!(report);
                    }
                    message
                },
                &state,
            )
            .await;
            assert_eq!(reply["outcome"]["execution"], "failed", "{reply}");
            assert_eq!(reply["outcome"]["effect"], "possible", "{reply}");
            assert_released(&state);
        }
    }

    #[tokio::test]
    async fn timed_out_eval_quarantine_lifts_when_the_page_settles_late() {
        let eval = json!({"type":"execute_js","script":"slow()","timeout_ms":50});
        let ipc = json!({"type":"ipc_execute_command","command":"save","timeout_ms":50});
        for (command, answer) in [
            (&eval, json!({"error": "TypeError: x", "effect": "none"})),
            (
                &eval,
                json!({"error": "Error: after write", "effect": "possible"}),
            ),
            (&ipc, json!({"result": {"ok": false, "error": "disk full"}})),
        ] {
            assert_a_late_answer_lifts_the_quarantine(command, answer).await;
        }
    }

    async fn assert_a_late_answer_lifts_the_quarantine(
        command: &serde_json::Value,
        mut answer: serde_json::Value,
    ) {
        let state = isolated_state();
        let (bridge, mut rx) = crate::bridge::test_queued_bridge().await;
        let arbiter = state.workflow.resources.clone();
        bridge.set_late_settlement_hook(std::sync::Arc::new(move |id, outcome| {
            arbiter.settle_late(id, outcome);
        }));
        let command: Command = serde_json::from_value(command.clone()).unwrap();
        let response = handle_command("ws".into(), command, &bridge, None, &state).await;
        let outcome = serde_json::to_value(response.outcome.unwrap()).unwrap();
        assert_eq!(outcome["execution"], "outcome_unknown", "{outcome}");
        let request = next_page_command(&mut rx).await;
        let request_id = request["id"].as_str().unwrap().to_string();

        // The next command is told exactly which request holds the quarantine.
        let command: Command =
            serde_json::from_value(json!({"type":"execute_js","script":"1"})).unwrap();
        let busy = handle_command("ws".into(), command, &bridge, None, &state).await;
        let busy = serde_json::to_value(busy.outcome.unwrap()).unwrap();
        assert_eq!(busy["error"]["code"], "resource_busy", "{busy}");
        assert!(
            busy["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&request_id),
            "{busy}"
        );

        // The page answers later, so nothing runs any more.
        answer["id"] = request["id"].clone();
        crate::bridge::test_page_message(&bridge, answer).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.workflow.resources.quarantined() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("late settlement released the quarantine");
        let listed = state.workflow.resources.list();
        assert_eq!(
            listed["lateSettlements"][0]["requestId"],
            request_id.as_str()
        );
        assert_released(&state);
    }

    #[tokio::test]
    async fn resources_command_lists_and_releases_quarantines_without_a_lease() {
        let state = isolated_state();
        let (bridge, _rx) = crate::bridge::test_queued_bridge().await;
        let lease = state
            .workflow
            .resources
            .try_acquire(vec!["ui".into()])
            .unwrap();
        lease.quarantine_request("outcome_unknown", Some("req-9"));
        drop(lease);
        let run = |value: serde_json::Value| {
            let command: Command = serde_json::from_value(value).unwrap();
            handle_command("ws".into(), command, &bridge, None, &state)
        };
        let listed = run(json!({"type":"resources"})).await;
        let listed = serde_json::to_value(&listed).unwrap();
        assert_eq!(
            listed["result"]["quarantined"][0]["requestId"], "req-9",
            "{listed}"
        );
        let refused = run(json!({"type":"resources","action":"release"})).await;
        assert!(refused.requires_quarantine() || refused.outcome.is_some());
        assert_eq!(state.workflow.resources.quarantined(), 1);
        let released =
            run(json!({"type":"resources","action":"release","requestId":"req-9"})).await;
        let released = serde_json::to_value(&released).unwrap();
        assert_eq!(
            released["result"]["released"][0]["requestId"], "req-9",
            "{released}"
        );
        assert_released(&state);
    }

    #[tokio::test]
    async fn read_only_tool_failure_releases_its_lease() {
        let state = isolated_state();
        let reply = run_against_page(
            json!({"type":"dom_snapshot"}),
            |id| json!({"id": id, "error": "snapshot exploded"}),
            &state,
        )
        .await;
        assert_eq!(reply["outcome"]["effect"], "none", "{reply}");
        assert_released(&state);
    }

    #[tokio::test]
    async fn cancelled_command_releases_its_lease() {
        let state = isolated_state();
        let (bridge, mut rx) = crate::bridge::test_queued_bridge().await;
        let command: Command =
            serde_json::from_value(json!({"type":"execute_js","script":"new Promise(() => {})"}))
                .unwrap();
        {
            let call = handle_command("ws".into(), command, &bridge, None, &state);
            tokio::pin!(call);
            tokio::select! {
                _ = &mut call => panic!("an unanswered script finished"),
                _ = next_page_command(&mut rx) => {}
            }
            assert!(
                state
                    .workflow
                    .resources
                    .try_acquire(vec!["ui".into()])
                    .is_err(),
                "the dispatched script holds the lease"
            );
        }
        assert_released(&state);
    }
}

#[cfg(test)]
mod connection_tests {
    use super::lease_release_tests::{isolated_state, next_page_command};
    use super::*;
    use serde_json::{Value, json};
    use std::time::Duration;

    pub(super) type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A connected client with a released client's limits (16 MiB frames, 64
    /// MiB messages), and the task that serves it.
    pub(super) async fn connect(
        bridge: &Bridge,
        state: &PluginState,
    ) -> (Client, tokio::task::JoinHandle<()>) {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (bridge, state) = (bridge.clone(), state.clone());
        let served = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve_client(stream, bridge, Arc::new(Mutex::new(None)), state).await;
        });
        let (client, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        (client, served)
    }

    pub(super) async fn send(client: &mut Client, command: Value) {
        let text = command.to_string();
        client.send(Message::Text(text.into())).await.unwrap();
    }

    pub(super) async fn reply(client: &mut Client) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(20), client.next()).await;
        let message = message.expect("a reply").unwrap().unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    fn active(state: &PluginState) -> usize {
        let listed = state.workflow.resources.list();
        listed["active"].as_array().unwrap().len()
    }

    #[tokio::test]
    async fn a_disconnect_drops_waiting_requests_and_lets_dispatched_ones_finish() {
        let state = isolated_state();
        let (bridge, mut page) = crate::bridge::test_queued_bridge().await;
        let (mut client, served) = connect(&bridge, &state).await;
        send(
            &mut client,
            json!({"id":"1","type":"execute_js","script":"first()"}),
        )
        .await;
        let first = next_page_command(&mut page).await;
        send(
            &mut client,
            json!({"id":"2","type":"execute_js","script":"second()"}),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .expect("the server notices the disconnect")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(active(&state), 1, "the dispatched script still runs");

        let answer = json!({"id": first["id"], "result": 1});
        crate::bridge::test_page_message(&bridge, answer).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while active(&state) > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the dispatched script finished");
        assert_eq!(state.workflow.resources.quarantined(), 0);
        let second = tokio::time::timeout(Duration::from_millis(200), page.recv()).await;
        assert!(second.is_err(), "nobody waits for it any more: {second:?}");
    }

    #[tokio::test]
    async fn long_requests_and_replies_keep_the_connection_open() {
        let state = isolated_state();
        let (bridge, mut page) = crate::bridge::test_queued_bridge().await;
        let (mut client, _served) = connect(&bridge, &state).await;
        // Longer than the 16 MiB frame that both sides used to allow.
        let long = "x".repeat(17 << 20);
        send(
            &mut client,
            json!({"id":"1","type":"execute_js","script":format!("/*{long}*/ 1")}),
        )
        .await;
        let request = next_page_command(&mut page).await;
        let answer = json!({"id": request["id"], "result": long});
        crate::bridge::test_page_message(&bridge, answer).await;
        let first = reply(&mut client).await;
        assert_eq!(first["result"].as_str().unwrap().len(), long.len());
        assert!(first["outcome"].get("data").is_none());
        send(&mut client, json!({"id":"2","type":"ping"})).await;
        assert_eq!(reply(&mut client).await["result"], "pong");
    }
}

#[cfg(test)]
mod command_tests {
    use super::connection_tests::{connect, reply, send};
    use super::lease_release_tests::{isolated_state, next_page_command};
    use super::*;
    use crate::workflow::resources::tool_resources;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    /// Valid requests that run page code: every command that can, and one
    /// request for each kind of script it builds.
    const PAGE_REQUESTS: &str = r##"
        {"type":"get_cached_dom"}
        {"type":"execute_js","script":"1 + 1"}
        {"type":"execute_js","script":"const a = 1; a + 1"}
        {"type":"execute_js","script":"return await Promise.resolve(1)","read_only":true}
        {"type":"dom_snapshot"}
        {"type":"dom_snapshot","mode":"structure","selector":"#a \"quoted\"","max_depth":3,"max_elements":9,"no_split":true,"react_enrich":false,"follow_portals":false,"shadow_dom":true}
        {"type":"find_element","selector":"#a"}
        {"type":"find_element","selector":"//a","strategy":"xpath"}
        {"type":"find_element","selector":"it's","strategy":"text"}
        {"type":"find_element","selector":"a+","strategy":"regex","target":"text"}
        {"type":"get_styles","selector":"#a"}
        {"type":"get_styles","selector":"@e1","properties":["color"]}
        {"type":"search_snapshot","pattern":"button","fresh":true}
        {"type":"interact","action":"click","selector":"#a"}
        {"type":"interact","action":"click","selector":"@e1"}
        {"type":"interact","action":"click","selector":"@e2"}
        {"type":"interact","action":"click","selector":"Save","strategy":"text"}
        {"type":"interact","action":"click","x":1.5,"y":2}
        {"type":"interact","action":"double-click","selector":"//a","strategy":"xpath"}
        {"type":"interact","action":"focus","selector":"#a"}
        {"type":"interact","action":"hover","selector":"#a"}
        {"type":"interact","action":"hover-off","selector":"#a"}
        {"type":"interact","action":"scroll","selector":"#a","direction":"up","distance":10}
        {"type":"interact","action":"scroll-into-view","selector":"@e1"}
        {"type":"interact","action":"check","selector":"#a"}
        {"type":"interact","action":"select","selector":"#a","value":"it's"}
        {"type":"interact","action":"drag","selector":"#a","target_selector":"#b"}
        {"type":"interact","action":"drag","selector":"@e1","target_selector":"@e2","steps":2,"duration_ms":1}
        {"type":"interact","action":"drag","x":1,"y":2,"target_x":3,"target_y":4,"drag_strategy":"html5dnd"}
        {"type":"keyboard","action":"type","text":"a"}
        {"type":"keyboard","action":"fill","selector":"#a","text":"it's \"a\""}
        {"type":"keyboard","action":"type","selector":"@e2","text":"a"}
        {"type":"keyboard","action":"press","key":"Enter","modifiers":["ctrl"]}
        {"type":"wait_for","selector":"#a","timeout":50}
        {"type":"wait_for","selector":"@e1","state":"hidden","timeout":50}
        {"type":"wait_for","text":"done","timeout":50}
        {"type":"wait_for","url":"/done","timeout":50}
        {"type":"wait_for","load_state":"load","timeout":50}
        {"type":"wait_for","function":"document.title === 'a'","timeout":50}
        {"type":"wait_for","function":"const a = 1; return a","timeout":50}
        {"type":"locator","role":"button","name":"Save"}
        {"type":"locator","text":"Save","action":"click"}
        {"type":"locator","label":"Name","action":"fill","value":"a"}
        {"type":"ipc_execute_command","command":"greet","args":{"name":"it's"}}
        {"type":"ipc_monitor","action":"start"}
        {"type":"ipc_monitor","action":"stop"}
        {"type":"debug_snapshot","include_dom":true,"include_screenshot":true}
        {"type":"webview_act_and_verify","action":"click","selector":"#a","wait_for_selector":"#b","verify_dom":true,"verify_screenshot":true,"timeout":50}
        {"type":"webview_act_and_verify","action":"type","selector":"#a","text":"b","wait_for_text":"b","timeout":50}
    "##;

    /// Valid requests for the commands that send no page code, or none without
    /// an app handle, which these tests do not have.
    const HOST_REQUESTS: &str = r##"
        {"type":"ping"}
        {"type":"workflow","operation":"workflow_capabilities"}
        {"type":"screenshot"}
        {"type":"screenshot","selector":"#a","annotate":true}
        {"type":"screenshot","selector":"@e1"}
        {"type":"inspection","operation":"runtime_health"}
        {"type":"select_element","action":"get","pickerId":"p"}
        {"type":"bridge_status"}
        {"type":"resources"}
        {"type":"get_pointed_element"}
        {"type":"window_list"}
        {"type":"window_info"}
        {"type":"window_focus"}
        {"type":"window_resize","width":800,"height":600}
        {"type":"backend_state"}
        {"type":"ipc_get_captured"}
        {"type":"ipc_emit_event","event_name":"saved"}
        {"type":"ipc_listen","action":"start","events":["saved"]}
        {"type":"ipc_listen","action":"stop"}
        {"type":"console_logs"}
        {"type":"clear_logs"}
        {"type":"read_log_file","source":"console"}
        {"type":"event_get_captured"}
        {"type":"runtime_get_captured"}
        {"type":"artifact_list"}
        {"type":"artifact_read","artifact":"a"}
        {"type":"artifact_compare","before":"a","after":"b"}
        {"type":"artifact_prune"}
        {"type":"debug_mark"}
    "##;

    fn requests(lines: &str) -> impl Iterator<Item = Value> {
        lines
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
    }

    fn command_type(request: &Value) -> String {
        request["type"].as_str().unwrap().to_owned()
    }

    /// Every WebSocket command, as serde names them to an unknown one.
    fn all_commands() -> BTreeSet<String> {
        let error = serde_json::from_value::<Command>(json!({"type": "?"}))
            .unwrap_err()
            .to_string();
        let (_, expected) = error.split_once("expected one of").expect(&error);
        expected
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect()
    }

    /// Caches a ref by selector and one by identity.
    async fn cache_refs(state: &PluginState, window: &str) {
        let refs = json!({
            "e1": {"tag":"button","role":"button","name":"Save","selector":"#save"},
            "e2": {"tag":"input","role":"textbox","name":"Name","selector":"#name","identity":"id-2"},
        });
        let refs = serde_json::from_value(refs).unwrap();
        state.number_refs(window).await.merge(refs).await;
    }

    /// A page on which everything is found and works.
    fn working_page(script: &str) -> Value {
        if script.contains("document.visibilityState") {
            return json!({"result": "visible"});
        }
        json!({"result": {
            "found": true, "dispatched": true, "action": "click", "tag": "button", "count": 1,
            "applied": true, "windowId": "main", "pageEpoch": "page-1",
            "snapshot": "- button", "refs": {}, "meta": {}, "base64": "AA==", "mimeType": "image/png",
        }})
    }

    /// Runs `request`, with the refs it may use cached, against a page that
    /// answers each script with `page(script)`. Returns those scripts and the
    /// reply on the wire.
    async fn run(
        request: &Value,
        page: impl Fn(&str) -> Value,
        state: &PluginState,
    ) -> (Vec<String>, Value) {
        run_in("main", request, page, state).await
    }

    /// [`run`] in an app whose only window is `window`.
    async fn run_in(
        window: &str,
        request: &Value,
        page: impl Fn(&str) -> Value,
        state: &PluginState,
    ) -> (Vec<String>, Value) {
        if request.to_string().contains("\"@e") {
            cache_refs(state, window).await;
        }
        let (bridge, mut rx) = crate::bridge::test_queued_bridge_for(window).await;
        let command: Command = serde_json::from_value(request.clone()).expect("a valid request");
        let call = handle_command("ws".into(), command, &bridge, None, state);
        tokio::pin!(call);
        let mut scripts = Vec::new();
        loop {
            tokio::select! {
                response = &mut call => return (scripts, serde_json::to_value(response).unwrap()),
                sent = next_page_command(&mut rx) => {
                    let script = sent["script"].as_str().unwrap().to_owned();
                    let mut answer = page(&script);
                    answer["id"] = sent["id"].clone();
                    scripts.push(script);
                    crate::bridge::test_page_message(&bridge, answer).await;
                }
            }
        }
    }

    /// What `program` prints for `input`, both JSON, or `None` without node.
    fn in_node(program: &str, input: &Value) -> Option<Value> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let program = format!(
            "const AsyncFunction = (async () => {{}}).constructor;
            const input = JSON.parse(require('fs').readFileSync(0, 'utf8'));
            const reply = value => process.stdout.write(JSON.stringify(value));
            {program}"
        );
        let mut node = Command::new("node")
            .args(["-e", &program])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let mut stdin = node.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).unwrap();
        drop(stdin);
        let output = node.wait_with_output().unwrap();
        assert!(output.status.success());
        Some(serde_json::from_slice(&output.stdout).unwrap())
    }

    /// Compiles `[label, script]` pairs as the page does and as native delivery
    /// does, and lists what failed.
    fn uncompilable(scripts: &[Value]) -> Option<Value> {
        const COMPILE: &str = r#"
            const failed = [];
            for (const [label, script] of input)
                for (const [form, body] of [['page', `return (${script})`], ['native', `return (\n${script}\n);`]])
                    try { new AsyncFunction(body); } catch (error) { failed.push(`${label} (${form}): ${error.message}`); }
            reply(failed);
        "#;
        in_node(COMPILE, &Value::from(scripts))
    }

    /// Runs `script` on a page that has no elements.
    fn empty_page(script: &str) -> Value {
        const RUN: &str = r#"
            globalThis.window = globalThis;
            // Its clock starts with it: Node can need longer to start than a command has.
            globalThis.__CONNECTOR_BOOTSTRAP__ = { now: () => performance.now() };
            globalThis.CSS = { escape: String };
            globalThis.XPathResult = {};
            globalThis.document = {
                visibilityState: 'visible', body: null, documentElement: null, activeElement: null,
                querySelector: () => null, querySelectorAll: () => [], elementFromPoint: () => null,
                evaluate: () => ({ singleNodeValue: null }),
            };
            new AsyncFunction(`return (${input})`)().then(
                result => reply({ result }), error => reply({ error: String(error), effect: 'none' }));
        "#;
        in_node(RUN, &json!(script)).unwrap()
    }

    #[tokio::test]
    async fn every_page_script_is_an_expression_the_page_can_compile() {
        let state = isolated_state();
        let mut commands = BTreeSet::new();
        let mut scripts = Vec::new();
        let mut silent = Vec::new();
        for (requests, runs_page_code) in [
            (requests(PAGE_REQUESTS), true),
            (requests(HOST_REQUESTS), false),
        ] {
            for request in requests {
                commands.insert(command_type(&request));
                let (sent, reply) = run(&request, working_page, &state).await;
                if runs_page_code && sent.is_empty() {
                    silent.push(format!("{request} sent no script: {reply}"));
                }
                scripts.extend(
                    sent.iter()
                        .map(|script| json!([request.to_string(), script])),
                );
            }
        }
        assert_eq!(commands, all_commands(), "a request for every command");
        assert!(silent.is_empty(), "{}", silent.join("\n"));
        if let Some(failed) = uncompilable(&scripts) {
            assert_eq!(failed, json!([]), "{failed:#}");
            let statements = json!(["statements", "const a = 1;\na + 1"]);
            let failed = uncompilable(&[statements]).unwrap();
            assert_eq!(failed.as_array().unwrap().len(), 2, "the check works");
        }
    }

    #[tokio::test]
    async fn without_a_window_main_its_commands_are_for_the_only_page() {
        let state = isolated_state();
        for request in requests(PAGE_REQUESTS) {
            let leases = std::cell::RefCell::new(String::new());
            let page = |script: &str| {
                let active = state.workflow.resources.list()["active"].to_string();
                leases.borrow_mut().push_str(&active);
                working_page(script)
            };
            let (sent, reply) = run_in("app", &request, page, &state).await;
            assert!(!sent.is_empty(), "{request} sent no script: {reply}");
            let leases = leases.into_inner();
            assert!(!leases.contains("ui/window/main"), "{request}: {leases}");
        }

        // The page reports its changes and its log under its own label.
        let read = json!({"type":"get_cached_dom"});
        for (changed, scripts) in [(true, 1), (false, 0), (true, 1)] {
            if changed {
                let window_id = "app".into();
                let notice = crate::state::DomEntry {
                    window_id,
                    ..Default::default()
                };
                state.push_dom(notice).await;
            }
            let (sent, reply) = run_in("app", &read, working_page, &state).await;
            assert_eq!(sent.len(), scripts, "changed {changed}: {reply}");
            assert_eq!(reply["result"]["window_id"], "app", "{reply}");
        }
        let entry = json!({"level":"error","message":"boom","timestamp":1,"window_id":"app"});
        state
            .push_logs(vec![serde_json::from_value(entry).unwrap()])
            .await;
        let logs = json!({"type":"console_logs"});
        let (_, reply) = run_in("app", &logs, working_page, &state).await;
        assert!(reply["result"].to_string().contains("boom"), "{reply}");
    }

    #[tokio::test]
    async fn a_command_for_main_does_not_go_to_another_window_while_main_reloads() {
        let state = isolated_state();
        let (bridge, mut settings) = crate::bridge::test_queued_bridge_for("settings").await;
        bridge.force_window_missing(Some(false));
        for request in [
            json!({"type":"execute_js","script":"1 + 1","timeout_ms":100}),
            json!({"type":"dom_snapshot"}),
            json!({"type":"console_logs"}),
        ] {
            let command = serde_json::from_value(request.clone()).unwrap();
            handle_command("ws".into(), command, &bridge, None, &state).await;
            assert!(settings.try_recv().is_err(), "{request}");
        }
    }

    /// Sends every request over a socket to a page on which everything works.
    async fn serve_every_command() {
        let state = isolated_state();
        let (bridge, mut rx) = crate::bridge::test_queued_bridge().await;
        let (mut client, _served) = connect(&bridge, &state).await;
        tokio::spawn(async move {
            while let Some(sent) = rx.recv().await {
                let sent: Value = serde_json::from_str(&sent).unwrap();
                let Some(script) = sent["script"].as_str() else {
                    continue;
                };
                let mut answer = working_page(script);
                answer["id"] = sent["id"].clone();
                crate::bridge::test_page_message(&bridge, answer).await;
            }
        });
        for mut request in requests(PAGE_REQUESTS).chain(requests(HOST_REQUESTS)) {
            println!("{request}");
            cache_refs(&state, "main").await;
            request["id"] = json!("1");
            send(&mut client, request).await;
            reply(&mut client).await;
        }
    }

    /// An app under development runs a debug build, whose frames are large, on
    /// worker threads with 2 MiB of stack. An overflow aborts the app.
    #[test]
    fn every_command_fits_a_quarter_of_the_stack_of_a_worker() {
        const CHILD: &str = "CONNECTOR_COMMAND_STACK_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let worker = std::thread::Builder::new().stack_size(512 << 10);
            let serve = || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(serve_every_command());
            };
            return worker.spawn(serve).unwrap().join().unwrap();
        }
        // In a process of its own, for this test to fail and not the whole
        // suite. The last request it prints needed too much.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::command_tests::every_command_fits_a_quarter_of_the_stack_of_a_worker",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let output = [child.stdout, child.stderr].concat();
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("1 passed"), "{output}");
    }

    /// Requests that are wrong, with the code each gets before anything runs.
    const REFUSED: &str = r##"
        {"code":"invalid_arguments","type":"execute_js","script":" "}
        {"code":"ref_not_cached","type":"screenshot","selector":"@e9"}
        {"code":"invalid_arguments","type":"screenshot","format":"gif"}
        {"code":"invalid_arguments","type":"dom_snapshot","mode":"bogus"}
        {"code":"invalid_arguments","type":"find_element","selector":"#a","strategy":"bogus"}
        {"code":"ref_not_cached","type":"get_styles","selector":"@e9"}
        {"code":"invalid_arguments","type":"search_snapshot","pattern":"("}
        {"code":"invalid_arguments","type":"search_snapshot","pattern":"a","mode":"bogus"}
        {"code":"invalid_arguments","type":"interact","action":"bogus","selector":"#a"}
        {"code":"invalid_arguments","type":"interact","action":"click"}
        {"code":"ref_not_cached","type":"interact","action":"click","selector":"@e9"}
        {"code":"invalid_arguments","type":"interact","action":"drag","target_selector":"#b"}
        {"code":"invalid_arguments","type":"interact","action":"drag","selector":"#a"}
        {"code":"invalid_arguments","type":"interact","action":"drag","selector":"#a","target_selector":"#b","drag_strategy":"bogus"}
        {"code":"ref_not_cached","type":"interact","action":"drag","selector":"@e9","target_selector":"#b"}
        {"code":"ref_not_cached","type":"interact","action":"drag","selector":"#a","target_selector":"@e9"}
        {"code":"invalid_arguments","type":"keyboard","action":"bogus"}
        {"code":"invalid_arguments","type":"keyboard","action":"fill","text":"a"}
        {"code":"ref_not_cached","type":"keyboard","action":"fill","selector":"@e9","text":"a"}
        {"code":"invalid_arguments","type":"locator"}
        {"code":"invalid_arguments","type":"locator","text":"Save","action":"bogus"}
        {"code":"invalid_arguments","type":"wait_for"}
        {"code":"ref_not_cached","type":"wait_for","selector":"@e9"}
        {"code":"invalid_arguments","type":"webview_act_and_verify","action":"bogus","selector":"#a"}
        {"code":"ref_not_cached","type":"webview_act_and_verify","action":"click","selector":"@e9"}
        {"code":"invalid_arguments","type":"debug_snapshot","since_mark":"missing"}
        {"code":"invalid_arguments","type":"window_resize","width":800}
        {"code":"invalid_arguments","type":"ipc_monitor","action":"bogus"}
        {"code":"invalid_arguments","type":"ipc_execute_command","command":""}
        {"code":"invalid_arguments","type":"ipc_emit_event","event_name":"not allowed!"}
        {"code":"invalid_arguments","type":"ipc_listen","action":"start"}
        {"code":"invalid_arguments","type":"ipc_listen","action":"start","events":["it's"]}
        {"code":"invalid_arguments","type":"ipc_listen","action":"bogus"}
        {"code":"invalid_arguments","type":"clear_logs","source":"bogus"}
        {"code":"invalid_arguments","type":"console_logs","pattern":"("}
        {"code":"invalid_arguments","type":"resources","action":"release"}
    "##;

    #[tokio::test]
    async fn a_wrong_request_is_told_why_and_quarantines_nothing() {
        let state = isolated_state();
        let mut covered = BTreeSet::new();
        let mut wrong = Vec::new();
        for mut request in requests(REFUSED) {
            let code = request.as_object_mut().unwrap().remove("code").unwrap();
            covered.insert(command_type(&request));
            let (scripts, reply) = run(&request, working_page, &state).await;
            let outcome = &reply["outcome"];
            if outcome["error"]["code"] != code
                || outcome["execution"] != "not_dispatched"
                || !scripts.is_empty()
            {
                wrong.push(format!("{request} is not {code}: {reply}"));
            }
            assert_eq!(state.workflow.resources.quarantined(), 0, "{request}");
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        // These have a route of their own, before the lease.
        covered.extend(["workflow", "inspection", "select_element"].map(str::to_owned));
        for request in requests(PAGE_REQUESTS).chain(requests(HOST_REQUESTS)) {
            let command = command_type(&request);
            let leased = !tool_resources(tool_name(&command), &request).is_empty();
            assert!(!leased || covered.contains(&command), "add a bad {command}");
        }
    }

    #[tokio::test]
    async fn a_malformed_request_does_not_wait_for_a_busy_window() {
        let state = isolated_state();
        let everything = vec!["backend".to_owned(), "ui".to_owned()];
        let _busy = state.workflow.resources.try_acquire(everything).unwrap();
        for request in [
            json!({"type":"ipc_monitor","action":"bogus"}),
            json!({"type":"search_snapshot","pattern":"("}),
            json!({"type":"interact","action":"drag","selector":"#a","target_selector":"#b","drag_strategy":"bogus"}),
        ] {
            let (_, reply) = run(&request, working_page, &state).await;
            let code = &reply["outcome"]["error"]["code"];
            assert_eq!(code, "invalid_arguments", "{request}: {reply}");
        }
    }

    /// Requests for an element that is not on the page. A ref the plugin knows
    /// is `stale_ref`, which no client retries with a selector.
    const GONE: &str = r##"
        {"code":"stale_ref","type":"interact","action":"click","selector":"@e1"}
        {"code":"stale_ref","type":"interact","action":"click","selector":"@e2"}
        {"code":"target_not_found","type":"interact","action":"click","selector":"#a"}
        {"code":"target_not_found","type":"interact","action":"click","x":1,"y":2}
        {"code":"stale_ref","type":"interact","action":"drag","selector":"@e1","target_selector":"#b"}
        {"code":"target_not_found","type":"interact","action":"drag","selector":"#a","target_selector":"@e2"}
        {"code":"stale_ref","type":"keyboard","action":"fill","selector":"@e1","text":"a"}
        {"code":"target_not_found","type":"keyboard","action":"fill","selector":"#a","text":"a"}
        {"code":"stale_ref","type":"webview_act_and_verify","action":"click","selector":"@e2"}
        {"code":"stale_ref","type":"get_styles","selector":"@e1"}
        {"code":"target_not_found","type":"get_styles","selector":"#a"}
    "##;

    #[tokio::test]
    async fn a_missing_element_is_told_apart_from_a_stale_ref_and_nothing_runs() {
        if in_node("reply(1);", &Value::Null).is_none() {
            return;
        }
        let state = isolated_state();
        let mut wrong = Vec::new();
        for mut request in requests(GONE) {
            let code = request.as_object_mut().unwrap().remove("code").unwrap();
            let (_, reply) = run(&request, empty_page, &state).await;
            let outcome = &reply["outcome"];
            if outcome["error"]["code"] != code || outcome["execution"] != "not_dispatched" {
                wrong.push(format!("{request} is not {code}: {reply}"));
            }
            assert_eq!(state.workflow.resources.quarantined(), 0, "{request}");
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[tokio::test]
    async fn a_harmless_failure_is_definite_and_quarantines_nothing() {
        let state = isolated_state();
        // A manifest that cannot be written.
        let manifest = state.log_dir.join("artifacts/manifest.jsonl");
        std::fs::create_dir_all(manifest).unwrap();
        let throws = |_: &str| json!({"error": "Error: page is not ready", "effect": "possible"});
        let empty = |_: &str| json!({"result": ""});
        let mut replies = Vec::new();
        for request in [
            json!({"type":"dom_snapshot"}),
            json!({"type":"search_snapshot","pattern":"a","fresh":true}),
            json!({"type":"find_element","selector":"#a"}),
            json!({"type":"get_styles","selector":"#a"}),
            json!({"type":"screenshot"}),
        ] {
            replies.push((request.clone(), run(&request, throws, &state).await.1));
        }
        let search = json!({"type":"search_snapshot","pattern":"a","fresh":true});
        replies.push((search.clone(), run(&search, empty, &state).await.1));
        for request in [
            json!({"type":"get_pointed_element"}),
            json!({"type":"window_resize","window_id":"missing","width":8,"height":6}),
            json!({"type":"window_info","window_id":"missing"}),
            json!({"type":"ipc_emit_event","event_name":"saved"}),
            json!({"type":"artifact_read","artifact":"missing"}),
            json!({"type":"artifact_compare","before":"missing","after":"gone"}),
            json!({"type":"artifact_prune"}),
        ] {
            replies.push((request.clone(), run(&request, working_page, &state).await.1));
        }
        for (request, reply) in replies {
            let outcome = &reply["outcome"];
            assert!(reply["error"].is_string(), "{request}: {reply}");
            assert_ne!(
                outcome["execution"], "outcome_unknown",
                "{request}: {reply}"
            );
            assert_eq!(outcome["effect"], "none", "{request}: {reply}");
        }
        assert_eq!(state.workflow.resources.quarantined(), 0);

        // The same through the embedded MCP server, whose arguments differ.
        let bridge = Bridge::start().unwrap();
        for args in [json!({"action":"bogus"}), json!({"action":"resize"})] {
            let result =
                crate::mcp_tools::call_tool("manage_window", &args, &bridge, None, &state).await;
            assert_eq!(result["isError"], true, "{args}: {result}");
        }
        assert_eq!(state.workflow.resources.quarantined(), 0);
    }
}
