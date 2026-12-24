//! MCP stdio server for tauri-plugin-connector.
//!
//! Reads JSON-RPC 2.0 requests from stdin, dispatches them to the
//! Tauri app via WebSocket, and writes responses to stdout.
//!
//! The app is discovered lazily on the first tool call, so the server starts
//! (and answers `initialize`/`tools/list`) before the app is running. Tool
//! calls run concurrently and can be stopped with `notifications/cancelled`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use connector_client::discovery::{env_value, ConnectionOptions};
use connector_client::mcp_protocol::{self, BoxFuture, McpServer, Message, Request};
use connector_client::tool_command::tool_result;
use connector_client::{project, ConnectorClient, ConnectorError};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};

use connector_mcp_server::session::Session;
use connector_mcp_server::tools;

/// `core` lists only the everyday tools.
const TOOLS_ENV: &str = "TAURI_CONNECTOR_MCP_TOOLS";

#[tokio::main]
async fn main() {
    let project = match project_arg(std::env::args().skip(1)) {
        Ok(project) => project,
        Err(error) => {
            eprintln!("[tauri-connector-mcp] {error}");
            std::process::exit(2);
        }
    };
    let server = Arc::new(Server::new(project));
    if let Some(project) = server.requested_project() {
        eprintln!("[tauri-connector-mcp] Serving project '{project}' only");
    }
    let in_flight = InFlight::default();
    let mut tasks = JoinSet::new();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err()
                || stdout.write_all(b"\n").await.is_err()
                || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    eprintln!("[tauri-connector-mcp] Server started on stdio (app discovered on first tool call)");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        while tasks.try_join_next().is_some() {}

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let replies = Replies::Lines(out_tx.clone());
        let message = match serde_json::from_str(trimmed) {
            Ok(message) => message,
            Err(e) => {
                let message = format!("Parse error: {e}");
                replies.send(mcp_protocol::error(
                    Value::Null,
                    mcp_protocol::PARSE_ERROR,
                    message,
                ));
                continue;
            }
        };
        let Value::Array(messages) = message else {
            let message = mcp_protocol::read(&message);
            receive(&server, message, replies, &in_flight, &mut tasks).await;
            continue;
        };
        let messages = match mcp_protocol::read_batch(&messages, server.version()) {
            Ok(messages) => messages,
            Err(reply) => {
                replies.send(reply);
                continue;
            }
        };
        let replies = Replies::Batch(Arc::new(Batch {
            out: out_tx.clone(),
            collected: StdMutex::default(),
        }));
        for message in messages {
            receive(&server, message, replies.clone(), &in_flight, &mut tasks).await;
        }
    }

    // stdin closed: let in-flight calls finish, then flush their output.
    while tasks.join_next().await.is_some() {}
    drop(out_tx);
    let _ = writer.await;
}

/// Handle one message, or send the reply to an invalid one. Tool calls go on
/// in `tasks`.
async fn receive(
    server: &Arc<Server>,
    message: Result<Message, Value>,
    replies: Replies,
    in_flight: &InFlight,
    tasks: &mut JoinSet<()>,
) {
    let request = match message {
        Ok(Message::Request(request)) => request,
        Ok(Message::Notification { method, params }) => {
            return handle_notification(&method, &params, in_flight);
        }
        Ok(Message::Response) => return,
        Err(reply) => return replies.send(reply),
    };

    if request.method != "tools/call" {
        // Cheap and order-sensitive (initialize sets the protocol), so
        // answer these inline.
        return replies.send(server.answer(&request).await);
    }

    let key = request_key(&request.id);
    let server = server.clone();
    let tracker = in_flight.clone();
    let task_key = key.clone();
    // Hold the task until it is registered, so `finish` always finds its
    // entry unless the request was cancelled.
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let abort = tasks.spawn(async move {
        let _ = ready_rx.await;
        let reply = server.answer(&request).await;
        if tracker.finish(&task_key) {
            replies.send(reply);
        }
    });
    in_flight.start(key, abort);
    let _ = ready_tx.send(());
}

fn handle_notification(method: &str, params: &Value, in_flight: &InFlight) {
    match method {
        "notifications/initialized" => {
            eprintln!("[tauri-connector-mcp] Client initialized");
        }
        "notifications/cancelled" => {
            let cancelled = params
                .get("requestId")
                .is_some_and(|id| in_flight.cancel(&request_key(id)));
            eprintln!("[tauri-connector-mcp] Request cancelled (in flight: {cancelled})");
        }
        method => {
            eprintln!("[tauri-connector-mcp] Unknown notification: {method}");
        }
    }
}

fn request_key(id: &Value) -> String {
    id.to_string()
}

/// Where the reply to a request goes.
#[derive(Clone)]
enum Replies {
    Lines(mpsc::UnboundedSender<String>),
    Batch(Arc<Batch>),
}

impl Replies {
    fn send(&self, reply: Value) {
        match self {
            Replies::Lines(out) => {
                let _ = out.send(reply.to_string());
            }
            Replies::Batch(batch) => batch.collected.lock().unwrap().push(reply),
        }
    }
}

/// The replies to one JSON-RPC batch. They leave as one array when the last
/// request is done or cancelled, and drops its share.
struct Batch {
    out: mpsc::UnboundedSender<String>,
    collected: StdMutex<Vec<Value>>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        let replies = std::mem::take(self.collected.get_mut().unwrap());
        // A batch of notifications is not answered at all.
        if !replies.is_empty() {
            let _ = self.out.send(Value::Array(replies).to_string());
        }
    }
}

/// Abort handles for running `tools/call` requests, keyed by JSON-RPC id.
#[derive(Clone, Default)]
struct InFlight(Arc<StdMutex<HashMap<String, AbortHandle>>>);

impl InFlight {
    fn start(&self, key: String, handle: AbortHandle) {
        self.0.lock().unwrap().insert(key, handle);
    }

    /// Mark a request done. Returns false if it was cancelled, in which case
    /// no response may be sent (the abort can land after the last await).
    fn finish(&self, key: &str) -> bool {
        self.0.lock().unwrap().remove(key).is_some()
    }

    fn cancel(&self, key: &str) -> bool {
        match self.0.lock().unwrap().remove(key) {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }
}

/// `--project <name>` / `--project=<name>`: only serve that project's app
/// (`TAURI_CONNECTOR_PROJECT` works too). Other arguments were always
/// ignored, so they still are, with a warning.
fn project_arg(args: impl IntoIterator<Item = String>) -> Result<Option<String>, String> {
    let mut args = args.into_iter();
    let mut project = None;
    while let Some(arg) = args.next() {
        if arg == "--project" {
            project = Some(
                args.next()
                    .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
                    .ok_or("--project needs a project name")?,
            );
        } else if let Some(value) = arg.strip_prefix("--project=") {
            if value.trim().is_empty() {
                return Err("--project needs a project name".into());
            }
            project = Some(value.to_owned());
        } else {
            eprintln!("[tauri-connector-mcp] Ignoring unknown argument '{arg}' (supported: --project <name>)");
        }
    }
    Ok(project)
}

/// `_meta` key for the project this server serves.
const PROJECT_META_KEY: &str = "dev.tauri-connector/project";

/// State shared by all requests.
struct Server {
    /// `--project`; `TAURI_CONNECTOR_PROJECT` applies when unset.
    project: Option<String>,
    core_tools: bool,
    /// For the client that sent `initialize`.
    session: Session,
    version: StdMutex<Option<&'static str>>,
    /// For requests that stand alone, by the instance that they name.
    instances: StdMutex<HashMap<Option<String>, Arc<Session>>>,
}

impl Server {
    fn new(project: Option<String>) -> Self {
        let core_tools = match env_value(TOOLS_ENV).as_deref() {
            Some("core") => true,
            None | Some("full") => false,
            Some(other) => {
                eprintln!("[tauri-connector-mcp] Ignoring {TOOLS_ENV}={other} (supported: core)");
                false
            }
        };
        Self {
            session: Session::new(ConnectionOptions {
                project: project.clone(),
                ..ConnectionOptions::from_current_dir()
            }),
            project,
            core_tools,
            version: StdMutex::default(),
            instances: StdMutex::default(),
        }
    }

    fn requested_project(&self) -> Option<String> {
        self.project
            .clone()
            .or_else(|| env_value(project::PROJECT_ENV))
    }

    /// The version `initialize` settled on.
    fn version(&self) -> Option<&'static str> {
        *self.version.lock().unwrap()
    }

    /// The connection for requests that stand alone and name this instance.
    fn instance(&self, id: Option<String>) -> Arc<Session> {
        let mut instances = self.instances.lock().unwrap();
        let session = instances
            .entry(id)
            .or_insert_with_key(|id| Arc::new(self.session.for_instance(id.clone())));
        session.clone()
    }

    async fn answer(&self, request: &Request) -> Value {
        if mcp_protocol::stands_alone(&request.method, &request.params) {
            return mcp_protocol::answer_stateless(&Stateless(self), request).await;
        }
        if request.method == "initialize" {
            *self.version.lock().unwrap() = Some(mcp_protocol::negotiate(&request.params));
        }
        mcp_protocol::answer(self, self.version(), request).await
    }

    /// Which project this server serves, through this connection.
    fn project_meta(&self, session: &Session) -> Value {
        let cwd = std::env::current_dir().unwrap_or_default();
        json!({ PROJECT_META_KEY: {
            "requested": self.requested_project(),
            "workingDirectoryProject": project::cwd_project_root(&cwd)
                .map(|root| root.to_string_lossy().into_owned()),
            "served": session.served(),
        } })
    }
}

/// Run a tool whose arguments are checked. `choose` tells how to reach another
/// app.
async fn run_tool(session: &Session, choose: &str, name: &str, arguments: &Value) -> Value {
    if tools::is_local(name) {
        let client = ConnectorClient::new();
        return tools::call_tool(&client, &session.host(), name, arguments).await;
    }
    match session.link().await {
        Ok(link) => tools::call_tool(&link.client, &link.app.host, name, arguments).await,
        Err(error) => {
            let message = format!(
                "Auto-connect failed: {error}. Start the app if it is not running, or {choose}."
            );
            tools::failed(name, ConnectorError::parse(&message))
        }
    }
}

impl McpServer for Server {
    fn tools(&self) -> Value {
        tools::tool_definitions(self.core_tools)
    }

    fn instructions(&self) -> String {
        tools::server_instructions(self.core_tools)
    }

    fn meta(&self) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async { Some(self.project_meta(&self.session)) })
    }

    fn call_tool<'a>(&'a self, name: &'a str, arguments: &'a Value) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            if let Err(error) = tools::check(name, arguments) {
                return tools::failed(name, error);
            }
            if name == "driver_session" {
                return match self.session.control(arguments).await {
                    Ok(text) => tool_result(name, arguments, Ok(text.into()), None),
                    Err(error) => tools::failed(name, ConnectorError::parse(&error)),
                };
            }
            let choose = "use driver_session to connect manually";
            run_tool(&self.session, choose, name, arguments).await
        })
    }
}

/// The server for requests that stand alone. What `driver_session` chose for
/// others does not count for them.
struct Stateless<'a>(&'a Server);

impl McpServer for Stateless<'_> {
    fn tools(&self) -> Value {
        tools::stateless_definitions(self.0.core_tools)
    }

    fn instructions(&self) -> String {
        let shared = tools::server_instructions(self.0.core_tools);
        format!("{shared}\nA call goes to this project's app, or to the one that its appInstanceId names.")
    }

    fn meta(&self) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async { Some(self.0.project_meta(&self.0.instance(None))) })
    }

    fn call_tool<'a>(&'a self, name: &'a str, arguments: &'a Value) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            if name == "driver_session" {
                let message = "unsupported_feature: driver_session needs a session from initialize; pass appInstanceId to each tool instead";
                return tools::failed(name, ConnectorError::parse(message));
            }
            let mut arguments = arguments.clone();
            let app = tools::take_app(name, &mut arguments);
            match app.and_then(|app| tools::check(name, &arguments).map(|()| app)) {
                Ok(app) => {
                    let choose = "name another one with appInstanceId";
                    run_tool(&self.0.instance(app), choose, name, &arguments).await
                }
                Err(error) => tools::failed(name, error),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn project_argument_is_parsed_and_other_arguments_are_ignored() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(project_arg(args(&[])).unwrap(), None);
        assert_eq!(
            project_arg(args(&["--project", "R2"])).unwrap().as_deref(),
            Some("R2")
        );
        assert_eq!(
            project_arg(args(&["--project=git-strata"]))
                .unwrap()
                .as_deref(),
            Some("git-strata")
        );
        assert!(project_arg(args(&["--project"])).is_err());
        assert!(project_arg(args(&["--project", "--other"])).is_err());
        assert_eq!(project_arg(args(&["--port", "9555"])).unwrap(), None);
    }

    #[tokio::test]
    async fn cancelling_aborts_an_in_flight_request() {
        let in_flight = InFlight::default();
        let mut tasks = JoinSet::new();
        let (tx, mut rx) = mpsc::unbounded_channel::<&str>();
        let tracker = in_flight.clone();
        let abort = tasks.spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if tracker.finish("7") {
                let _ = tx.send("late response");
            }
        });
        in_flight.start(request_key(&json!(7)), abort);

        handle_notification(
            "notifications/cancelled",
            &json!({ "requestId": 7 }),
            &in_flight,
        );
        let joined = tasks.join_next().await.unwrap();
        assert!(joined.unwrap_err().is_cancelled());
        assert!(
            rx.recv().await.is_none(),
            "cancelled request must not reply"
        );
        assert!(!in_flight.cancel("7"), "entry is removed after cancel");
    }

    #[tokio::test]
    async fn finished_requests_still_reply_and_unregister() {
        let in_flight = InFlight::default();
        let mut tasks = JoinSet::new();
        let (tx, mut rx) = mpsc::unbounded_channel::<&str>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let tracker = in_flight.clone();
        let abort = tasks.spawn(async move {
            let _ = go_rx.await;
            if tracker.finish("\"a\"") {
                let _ = tx.send("response");
            }
        });
        in_flight.start(request_key(&json!("a")), abort);
        go_tx.send(()).unwrap();
        tasks.join_next().await.unwrap().unwrap();
        assert_eq!(rx.recv().await, Some("response"));
        assert!(!in_flight.cancel("\"a\""));
    }

    #[test]
    fn a_batch_is_answered_once_all_its_requests_are_done_or_cancelled() {
        let (out, mut lines) = mpsc::unbounded_channel();
        let batch = || {
            Replies::Batch(Arc::new(Batch {
                out: out.clone(),
                collected: StdMutex::default(),
            }))
        };
        let (first, second) = {
            let replies = batch();
            (replies.clone(), replies)
        };
        second.send(json!({ "id": 2 }));
        drop(second);
        assert!(lines.try_recv().is_err(), "one request still runs");
        first.send(json!({ "id": 1 }));
        drop(first);
        assert_eq!(lines.try_recv().unwrap(), r#"[{"id":2},{"id":1}]"#);
        // Only notifications, or everything cancelled.
        drop(batch());
        assert!(lines.try_recv().is_err());
    }
}
