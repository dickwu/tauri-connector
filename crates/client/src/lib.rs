//! Shared WebSocket client for connecting to tauri-plugin-connector.
//!
//! Both the MCP server and CLI use this crate to communicate with the
//! running Tauri app's connector plugin over WebSocket.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

pub mod batch;
pub mod discovery;
pub mod error;
pub mod identity;
pub mod inspection;
pub mod mcp_protocol;
pub mod outcome;
pub mod ports;
pub mod project;
pub mod screen;
pub mod setup;
pub mod tool_command;
pub mod workflow;

pub use error::ConnectorError;
use outcome::ExecutionOutcome;

/// Longest wait for a connection to be usable: socket, handshake and, for a
/// pinned app, its identity.
pub const CONNECT_TIMEOUT_MS: u64 = 2_000;

/// Largest WebSocket message the client and the plugin send or accept. The
/// plugin answers `response_too_large` instead of sending more.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Page-side `execute_js` deadline the plugin applies when none is given.
pub const DEFAULT_EVAL_TIMEOUT_MS: u64 = 30_000;
/// Largest `execute_js` deadline the plugin accepts.
pub const MAX_EVAL_TIMEOUT_MS: u64 = 600_000;
/// Margin so the plugin's typed timeout reply arrives before the client gives up.
pub const EVAL_CLIENT_MARGIN_MS: u64 = 5_000;

/// How long the plugin queues a request behind a conflicting lease before it
/// replies `resource_busy` (shared so client waits cover the queue).
pub const LEASE_QUEUE_WAIT_MS: u64 = 15_000;

/// How long the plugin keeps an unknown-outcome quarantine before it lifts
/// itself (no late settlement, no explicit `resources release`).
pub const QUARANTINE_TTL_MS: u64 = 60_000;

/// Client wait for a command whose own work may take `operation_ms`: the
/// plugin's lease queue, the work, then a margin for the typed reply. A
/// client that gives up earlier reports an unknown outcome for a command
/// that still runs.
pub const fn command_timeout_ms(operation_ms: u64) -> u64 {
    LEASE_QUEUE_WAIT_MS
        .saturating_add(operation_ms)
        .saturating_add(EVAL_CLIENT_MARGIN_MS)
}

/// Client wait for a protected `webview_screenshot` with the given capture
/// deadline.
pub fn screenshot_client_timeout_ms(capture_timeout_ms: Option<u64>) -> u64 {
    command_timeout_ms(capture_timeout_ms.unwrap_or(10_000).min(30_000))
}

/// Client wait for an `execute_js` with the given page deadline.
pub fn eval_client_timeout_ms(page_timeout_ms: Option<u64>) -> u64 {
    command_timeout_ms(
        page_timeout_ms
            .unwrap_or(DEFAULT_EVAL_TIMEOUT_MS)
            .clamp(1, MAX_EVAL_TIMEOUT_MS),
    )
}

/// Open a plugin's WebSocket with the message limits both sides share.
async fn open_socket(
    host: &str,
    port: u16,
    limit: Duration,
) -> Result<WebSocketStream<TcpStream>, ConnectorError> {
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let address = format!("{host}:{port}");
    // On this machine a connection stays pending when too many wait for a
    // paused app. Elsewhere that says nothing: another machine may be off, and
    // Windows reports a refusal only after about two seconds.
    let mut taken = !cfg!(windows) && discovery::is_local(host);
    let connecting = async {
        let stream = TcpStream::connect(&address).await?;
        taken = true;
        let url = format!("ws://{address}");
        tokio_tungstenite::client_async_with_config(url, stream, Some(limits)).await
    };
    match tokio::time::timeout(limit, connecting).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(error)) => Err(ConnectorError::parse(&format!(
            "WebSocket connection failed: {address}: {error}"
        ))),
        Err(_) => Err(no_answer(host, port, taken.then_some(limit))),
    }
}

/// `silent` is how long something that took the connection said nothing.
fn no_answer(host: &str, port: u16, silent: Option<Duration>) -> ConnectorError {
    let text = format!("WebSocket connection failed: no answer from {host}:{port}");
    match silent {
        Some(limit) => ConnectorError::silence(&format!(
            "{text} within {} s. The app may be paused in a debugger, or the machine may be busy. Try again",
            limit.as_secs_f64()
        )),
        None => ConnectorError::parse(&text),
    }
}

/// A command's result and, from plugins that report it, what is known about
/// its execution. Inspection and workflow commands report no outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub result: Value,
    pub outcome: Option<ExecutionOutcome>,
}

fn read_reply(mut response: Map<String, Value>) -> Result<Reply, ConnectorError> {
    let mut outcome = response.remove("outcome");
    if let Some(error) = response.remove("error") {
        return Err(ConnectorError::from_reply(&error, outcome.as_ref()));
    }
    let result = response.remove("result").unwrap_or(Value::Null);
    // Plugins up to 0.17.12 send the result a second time as `outcome.data`.
    if let Some(Value::Object(outcome)) = &mut outcome {
        if outcome.get("data") == Some(&result) {
            outcome.remove("data");
        }
    }
    Ok(Reply {
        result,
        outcome: outcome.and_then(|outcome| ExecutionOutcome::deserialize(outcome).ok()),
    })
}

struct PendingRequest {
    tx: oneshot::Sender<Result<Reply, ConnectorError>>,
}

type PendingMap = Arc<Mutex<HashMap<String, PendingRequest>>>;

/// Removing a local waiter never means the remote operation was cancelled.
struct PendingGuard {
    pending: PendingMap,
    id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

/// Once a request is queued, losing its reply cannot prove that it did not run.
fn reply_lost(reason: &str, request_id: &str) -> String {
    format!("outcome_unknown: {reason} (requestId: {request_id}); remote execution may continue")
}

fn reject_pending(pending: &PendingMap, reason: &str) {
    for (id, req) in pending.lock().unwrap().drain() {
        let error = ConnectorError::parse(&reply_lost(reason, &id));
        let _ = req.tx.send(Err(error));
    }
}

/// WebSocket client that communicates with tauri-plugin-connector.
pub struct ConnectorClient {
    write_tx: Option<mpsc::UnboundedSender<String>>,
    pending: PendingMap,
    _reader_handle: Option<tokio::task::JoinHandle<()>>,
    expected_instance: Mutex<Option<String>>,
    /// This connection's app reported its identity and speaks the inspection
    /// protocol, so [`Self::inspect`] need not ask again.
    verified: AtomicBool,
}

impl ConnectorClient {
    pub fn new() -> Self {
        Self {
            write_tx: None,
            pending: Arc::new(Mutex::new(HashMap::new())),
            _reader_handle: None,
            expected_instance: Mutex::new(None),
            verified: AtomicBool::new(false),
        }
    }

    /// Connect to the plugin's WebSocket server, within
    /// [`CONNECT_TIMEOUT_MS`].
    pub async fn connect(&mut self, host: &str, port: u16) -> Result<(), String> {
        Ok(self.open(host, port).await?)
    }

    /// [`Self::connect`] with a typed error, which tells an app that does not
    /// react from one that is gone (see [`ConnectorError::is_silence`]).
    pub async fn open(&mut self, host: &str, port: u16) -> Result<(), ConnectorError> {
        let limit = Duration::from_millis(CONNECT_TIMEOUT_MS);
        self.open_within(host, port, limit).await
    }

    async fn open_within(
        &mut self,
        host: &str,
        port: u16,
        limit: Duration,
    ) -> Result<(), ConnectorError> {
        let deadline = Instant::now() + limit;
        self.disconnect().await;
        // An old I/O task finishing concurrently must not reject requests made
        // on the replacement connection.
        self.pending = Arc::new(Mutex::new(HashMap::new()));

        let (ws_write, ws_read) = open_socket(host, port, limit).await?.split();

        // One task owns both halves: exiting either direction drops the other,
        // closes the queue, and releases all waiters. No detached writer remains.
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let pending = self.pending.clone();
        let reader_handle = tokio::spawn(async move {
            let mut ws_write = ws_write;
            let mut ws_read = ws_read;
            loop {
                tokio::select! {
                    outbound = write_rx.recv() => {
                        match outbound {
                            Some(msg) => {
                                if ws_write.send(Message::Text(msg.into())).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    inbound = ws_read.next() => {
                        match inbound {
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(response) = serde_json::from_str::<Map<String, Value>>(&text) {
                                    let id = response.get("id").and_then(Value::as_str).unwrap_or("");
                                    let waiting = pending.lock().unwrap().remove(id);
                                    if let Some(req) = waiting {
                                        let _ = req.tx.send(read_reply(response));
                                    }
                                }
                            }
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                            Some(Ok(_)) => {}
                        }
                    }
                }
            }
            write_rx.close();
            reject_pending(&pending, "Connection closed");
        });

        self.write_tx = Some(write_tx);
        self._reader_handle = Some(reader_handle);
        let pinned = self.expected_instance.lock().unwrap().is_some();
        if pinned {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Err(error) = self.identify(None, left).await {
                let silent = self.is_connected().then_some(limit);
                self.disconnect().await;
                return Err(match error.code() {
                    "outcome_unknown" => no_answer(host, port, silent),
                    _ => error,
                });
            }
        }
        Ok(())
    }

    /// Pin the application expected by discovery or a previously returned handle.
    /// Reconnecting does not clear this binding and cannot silently switch applications.
    pub fn bind_instance(&self, instance: &str) -> Result<(), String> {
        let mut expected = self.expected_instance.lock().unwrap();
        if expected.as_deref().is_some_and(|old| old != instance) {
            return Err("app_identity_mismatch: client is bound to another app instance".into());
        }
        *expected = Some(instance.to_owned());
        Ok(())
    }

    pub async fn verify_app_identity(
        &self,
        auth_token: Option<&str>,
    ) -> Result<identity::AppIdentity, String> {
        Ok(self
            .identify(auth_token, Duration::from_millis(2_000))
            .await?)
    }

    /// Ask the app who it is, with `auth_token` or the environment's, and
    /// hold this client to the answer.
    async fn identify(
        &self,
        auth_token: Option<&str>,
        wait: Duration,
    ) -> Result<identity::AppIdentity, ConnectorError> {
        let mut args = serde_json::json!({});
        if let Some(token) = auth_token
            .map(str::to_owned)
            .or_else(discovery::workflow_token)
        {
            args["authToken"] = serde_json::json!(token);
        }
        let reply = self
            .call(
                serde_json::json!({"type":"inspection","operation":"app_identity","args":args}),
                wait.as_millis() as u64,
            )
            .await?;
        let identity = identity::AppIdentity::parse(reply.result)
            .map_err(|error| ConnectorError::parse(&error))?;
        self.bind_instance(&identity.app_instance_id)
            .map_err(|error| ConnectorError::parse(&error))?;
        self.verified.store(
            identity.inspection_protocol_version == inspection::INSPECTION_PROTOCOL_VERSION,
            Ordering::Relaxed,
        );
        Ok(identity)
    }

    /// Forward to the application-owned inspection service after capability and identity checks.
    /// A failed response is never retried and no arbitrary JS fallback exists.
    pub async fn inspect(&self, operation: &str, arguments: &Value) -> Result<Value, String> {
        let mut args = arguments.clone();
        if !args.is_object() {
            return Err("invalid_arguments: arguments must be an object".into());
        }
        if args.get("authToken").is_none() {
            if let Some(token) = discovery::workflow_token() {
                args["authToken"] = serde_json::json!(token);
            }
        }
        for field in [
            "pickerId",
            "captureSessionId",
            "artifactId",
            "artifact",
            "before",
            "after",
            "baselineId",
            "currentId",
        ] {
            if let Some(instance) = args
                .get(field)
                .and_then(Value::as_str)
                .and_then(identity::instance_from_handle)
            {
                self.bind_instance(instance)?;
            }
        }
        if operation == "webview_select_element" {
            let request = inspection::PickerRequest::parse(&args).map_err(|e| e.to_string())?;
            if request.action == "start" && request.request_key.is_none() {
                args["requestKey"] = serde_json::json!(inspection::new_request_key());
            }
        }
        let verified = self.verified.load(Ordering::Relaxed);
        if !verified {
            let capabilities = self
                .send_with_timeout(serde_json::json!({"type":"bridge_status"}), 2000)
                .await?;
            if capabilities
                .get("inspectionProtocolVersion")
                .and_then(Value::as_u64)
                != Some(inspection::INSPECTION_PROTOCOL_VERSION)
            {
                return Err(format!("capability_unavailable: connected app's tauri-plugin-connector predates inspection protocol v1 (added in {}); upgrade the host app's plugin (0.17.2 or later recommended) and restart it", discovery::IDENTITY_PLUGIN_VERSION));
            }
        }
        if !verified || operation == "app_identity" {
            let identity = self
                .verify_app_identity(args.get("authToken").and_then(Value::as_str))
                .await?;
            if operation == "app_identity" {
                return Ok(serde_json::json!(identity));
            }
        }
        let wait_ms = args
            .get("waitMs")
            .and_then(Value::as_u64)
            .unwrap_or(10000)
            .min(10000);
        let transport_timeout = if operation == "webview_screenshot" {
            screenshot_client_timeout_ms(args.get("timeoutMs").and_then(Value::as_u64))
        } else {
            command_timeout_ms(wait_ms + 10_000)
        };
        let recovery_key = args.get("requestKey").cloned();
        self.send_with_timeout(
            serde_json::json!({"type":"inspection","operation":operation,"args":args}),
            transport_timeout,
        )
        .await
        .map_err(|error| {
            if operation != "webview_select_element" {
                return error;
            }
            if let Some(key) = recovery_key {
                let mut report = serde_json::from_str::<Value>(&error)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| serde_json::json!({"error":error}));
                report["requestKey"] = key;
                report.to_string()
            } else {
                error
            }
        })
    }

    /// Disconnect from the WebSocket server.
    pub async fn disconnect(&mut self) {
        self.write_tx = None;
        self.verified.store(false, Ordering::Relaxed);
        if let Some(handle) = self._reader_handle.take() {
            handle.abort();
        }
        reject_pending(&self.pending, "Disconnected");
    }

    /// Check if connected.
    pub fn is_connected(&self) -> bool {
        self.write_tx.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    /// Send a command and wait for a response as long as that command may take
    /// (see [`tool_command::client_timeout_ms`]).
    pub async fn send(&self, command: Value) -> Result<Value, String> {
        let timeout_ms = tool_command::client_timeout_ms(&command);
        self.send_with_timeout(command, timeout_ms).await
    }

    /// Send a command with a custom timeout (see [`command_timeout_ms`]).
    pub async fn send_with_timeout(
        &self,
        command: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        Ok(self.call(command, timeout_ms).await?.result)
    }

    /// Send a command and wait for its typed reply. `timeout_ms` should cover
    /// the plugin's queue too: see [`command_timeout_ms`].
    pub async fn call(&self, command: Value, timeout_ms: u64) -> Result<Reply, ConnectorError> {
        // Validate and serialize before registering any request state.
        let Value::Object(mut msg) = command else {
            return Err(ConnectorError::parse("Command must be a JSON object"));
        };
        let write_tx = self
            .write_tx
            .as_ref()
            .ok_or_else(|| ConnectorError::parse("Not connected"))?;
        let id = uuid::Uuid::new_v4().to_string();
        msg.insert("id".to_string(), Value::String(id.clone()));
        let json = Value::Object(msg).to_string();
        if json.len() > MAX_MESSAGE_BYTES {
            // The plugin would stop reading, and every other call with it.
            return Err(ConnectorError::parse(&format!(
                "invalid_arguments: the request is {} MiB, over the {} MiB limit. Send less at once",
                json.len().div_ceil(1 << 20),
                MAX_MESSAGE_BYTES >> 20
            )));
        }
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(id.clone(), PendingRequest { tx });
        let _waiter = PendingGuard {
            pending: self.pending.clone(),
            id: id.clone(),
        };
        write_tx
            .send(json)
            .map_err(|_| ConnectorError::parse("not_dispatched: Send failed: connection closed"))?;

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConnectorError::parse(&reply_lost(
                "Response channel closed",
                &id,
            ))),
            Err(_) => Err(ConnectorError::parse(&with_lock_note(reply_lost(
                "Request timeout",
                &id,
            )))),
        }
    }
}

/// Append [`screen::SCREEN_LOCKED_NOTE`] when the screen is locked, so a
/// throttled app is not mistaken for a dead one.
pub fn with_lock_note(message: String) -> String {
    match screen::locked_note() {
        Some(note) if !message.contains(screen::SCREEN_LOCKED) => format!("{message}\n\n{note}"),
        _ => message,
    }
}

impl Drop for ConnectorClient {
    fn drop(&mut self) {
        self.write_tx = None;
        if let Some(handle) = self._reader_handle.take() {
            handle.abort();
        }
        reject_pending(&self.pending, "Client dropped");
    }
}

impl Default for ConnectorClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod transport_tests {
    #[test]
    fn eval_client_deadline_outlives_the_page_deadline() {
        // 0.17.6: a screenshot queued behind a 22 s eval timed out on the
        // client at 15 s (10 s capture + 5 s) before the 15 s lease wait.
        assert_eq!(super::screenshot_client_timeout_ms(None), 30_000);
        assert_eq!(super::screenshot_client_timeout_ms(Some(99_000)), 50_000);
        assert!(super::screenshot_client_timeout_ms(Some(1)) > super::LEASE_QUEUE_WAIT_MS);
        // The same holds for an eval: 15 s in the queue, then its own time.
        assert_eq!(super::eval_client_timeout_ms(None), 50_000);
        assert_eq!(super::eval_client_timeout_ms(Some(120_000)), 140_000);
        assert_eq!(super::eval_client_timeout_ms(Some(0)), 20_001);
        assert_eq!(super::eval_client_timeout_ms(Some(u64::MAX)), 620_000);
        assert_eq!(super::command_timeout_ms(u64::MAX), u64::MAX);
    }

    use super::*;
    use serde_json::json;

    fn queued_client() -> (ConnectorClient, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut client = ConnectorClient::new();
        client.write_tx = Some(tx);
        (client, rx)
    }

    #[tokio::test]
    async fn invalid_command_does_not_register_a_waiter() {
        let (client, _rx) = queued_client();
        assert!(client.send(Value::Null).await.is_err());
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_enqueue_removes_waiter() {
        let (client, rx) = queued_client();
        drop(rx);
        assert!(client.send(json!({"command": "test"})).await.is_err());
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dropped_send_future_removes_waiter_without_remote_cancellation() {
        let (client, mut rx) = queued_client();
        let client = Arc::new(client);
        let cloned = client.clone();
        let task = tokio::spawn(async move { cloned.send(json!({"command": "test"})).await });
        let dispatched = rx.recv().await.unwrap();
        assert!(serde_json::from_str::<Value>(&dispatched).unwrap()["id"].is_string());
        assert_eq!(client.pending.lock().unwrap().len(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(client.pending.lock().unwrap().is_empty());
        assert!(
            rx.try_recv().is_err(),
            "dropping the waiter must not send another command"
        );
    }

    #[tokio::test]
    async fn timeout_retains_unknown_remote_outcome_and_request_id() {
        let (client, mut rx) = queued_client();
        let error = client
            .send_with_timeout(json!({"command": "test"}), 1)
            .await
            .unwrap_err();
        let sent: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert!(error.contains("outcome_unknown"), "{error}");
        assert!(error.contains(sent["id"].as_str().unwrap()), "{error}");
        assert!(client.pending.lock().unwrap().is_empty());
    }

    async fn fixture_client(
        response: Option<Value>,
    ) -> (ConnectorClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command = socket.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
            if let Some(mut response) = response {
                response["id"] = command["id"].clone();
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await
                    .unwrap();
            }
            socket.close(None).await.unwrap();
        });
        let mut client = ConnectorClient::new();
        client.connect("127.0.0.1", port).await.unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn closed_socket_cleans_pending_and_preserves_unknown_remote_state() {
        let (client, server) = fixture_client(None).await;
        let error = client.send(json!({"command":"write"})).await.unwrap_err();
        assert!(error.contains("outcome_unknown"));
        assert!(error.contains("requestId:"));
        assert!(client.pending.lock().unwrap().is_empty());
        server.await.unwrap();
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn protocol_error_retains_the_explicit_outcome_envelope() {
        let outcome =
            json!({"execution":"completed", "verification":"failed", "effect":"possible"});
        let (client, server) = fixture_client(Some(
            json!({"error":"Postcondition failed", "outcome":outcome}),
        ))
        .await;
        let error = client.send(json!({"command":"write"})).await.unwrap_err();
        let envelope: Value = serde_json::from_str(&error).unwrap();
        assert_eq!(envelope["outcome"], outcome);
        assert_eq!(envelope["error"], "Postcondition failed");
        assert!(client.pending.lock().unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn business_error_fields_remain_successful_data() {
        let data = json!({"error":"user content", "found":false, "ok":false});
        let (client, server) = fixture_client(Some(json!({"result":data}))).await;
        assert_eq!(client.send(json!({"command":"read"})).await.unwrap(), data);
        assert!(client.pending.lock().unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_reply_carries_its_outcome_and_the_result_only_once() {
        let outcome = json!({"execution":"completed", "verification":"not_requested",
            "effect":"none", "data":{"saved":true}, "warnings":["slow page"]});
        let (client, server) =
            fixture_client(Some(json!({"result":{"saved":true}, "outcome":outcome}))).await;
        let reply = client.call(json!({"type":"write"}), 30_000).await.unwrap();
        assert_eq!(reply.result, json!({"saved":true}));
        let outcome = reply.outcome.expect("outcome");
        assert!(outcome.is_success(false));
        assert_eq!(outcome.warnings, ["slow page"]);
        assert_eq!(outcome.data, Value::Null);
        server.await.unwrap();

        let (client, server) = fixture_client(Some(json!({"result":7}))).await;
        let reply = client.call(json!({"type":"inspection"}), 30_000).await;
        assert_eq!(
            reply,
            Ok(Reply {
                result: json!(7),
                outcome: None
            })
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_call_says_whether_the_command_ran() {
        let refused = json!({"execution":"not_dispatched", "verification":"not_requested",
            "effect":"none", "error":{"code":"resource_busy", "stage":"acquiring", "message":"held"}});
        let (client, server) =
            fixture_client(Some(json!({"error":"held", "outcome":refused}))).await;
        let error = client
            .call(json!({"type":"write"}), 30_000)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "resource_busy");
        let execution = |error: &ConnectorError| error.outcome().map(|o| o.execution);
        assert_eq!(
            execution(&error),
            Some(outcome::ExecutionStatus::NotDispatched)
        );
        server.await.unwrap();
        // The client learns only a moment later that the app has hung up.
        while client.is_connected() {
            tokio::task::yield_now().await;
        }

        let error = client
            .call(json!({"type":"write"}), 30_000)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "not_dispatched");
        let (client, server) = fixture_client(None).await;
        let error = client
            .call(json!({"type":"write"}), 30_000)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "outcome_unknown");
        assert_eq!(
            execution(&error),
            Some(outcome::ExecutionStatus::OutcomeUnknown)
        );
        server.await.unwrap();
        let error = ConnectorClient::new()
            .call(json!({"type":"write"}), 30_000)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "not_connected");
    }

    #[tokio::test]
    async fn a_reply_larger_than_the_default_frame_limit_arrives() {
        let text = "x".repeat(17 * 1024 * 1024);
        let (client, server) = fixture_client(Some(json!({"result":text}))).await;
        let reply = client.call(json!({"type":"read"}), 30_000).await.unwrap();
        assert_eq!(reply.result.as_str().map(str::len), Some(17 * 1024 * 1024));
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn send_waits_as_long_as_the_command_may_take() {
        let (client, _sent) = queued_client();
        let started = Instant::now();
        let command = json!({"type":"ipc_execute_command","command":"sync","timeout_ms":60_000});
        let error = client.send(command).await.unwrap_err();
        assert!(error.starts_with("outcome_unknown"), "{error}");
        // The plugin's queue, the command itself and a margin.
        assert_eq!(started.elapsed().as_secs(), 15 + 60 + 5);
    }

    #[tokio::test]
    async fn a_request_over_the_message_limit_is_not_sent() {
        let (client, mut sent) = queued_client();
        let script = "x".repeat(MAX_MESSAGE_BYTES);
        let command = json!({"type":"execute_js","script":script});
        let error = client.call(command, 10).await.unwrap_err();
        assert_eq!(error.code(), "invalid_arguments");
        let execution = error.outcome().unwrap().execution;
        assert_eq!(execution, outcome::ExecutionStatus::NotDispatched);
        let text = error.to_string();
        assert!(text.contains("65 MiB, over the 64 MiB limit"), "{text}");
        assert!(sent.try_recv().is_err());
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connecting_gives_up_when_nobody_answers() {
        // One port accepts and stays silent; the other completes the handshake
        // and then never confirms which app it is.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mute = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mute_port = mute.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = mute.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });
        let mut refused = ConnectorClient::new();
        let mut unanswered = ConnectorClient::new();
        let mut unidentified = ConnectorClient::new();
        unidentified.bind_instance("expected").unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        // A locked screen suspends the page, not the plugin that answers here.
        screen::force_screen_locked(Some(Some(true)));
        let started = Instant::now();
        let (first, second) = tokio::join!(
            unanswered.open("127.0.0.1", silent_port),
            unidentified.open("127.0.0.1", mute_port),
        );
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_millis(CONNECT_TIMEOUT_MS + 3_000),
            "{waited:?}"
        );
        for (answer, port) in [(first, silent_port), (second, mute_port)] {
            let error = answer.unwrap_err();
            assert_eq!(error.code(), "connection_failed");
            assert!(error.is_silence());
            assert_eq!(
                error.to_string(),
                format!("WebSocket connection failed: no answer from 127.0.0.1:{port} within 2 s. The app may be paused in a debugger, or the machine may be busy. Try again")
            );
        }
        assert!(!unanswered.is_connected() && !unidentified.is_connected());
        server.await.unwrap();
        // Nothing listens there.
        let error = refused.open("127.0.0.1", 1).await.unwrap_err();
        assert_eq!(error.code(), "connection_failed");
        assert!(!error.is_silence());
        assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
        screen::force_screen_locked(None);
    }

    #[tokio::test]
    async fn a_port_is_silent_only_if_something_there_took_the_connection() {
        // Hangs up when it is asked which app it is.
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hangs_up = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = server.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await;
        });
        let mut cases = vec![("127.0.0.1", hangs_up, false)];
        // The system takes connections for a paused app until too many wait.
        let listen = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (paused, full) = (listen(), listen());
        if cfg!(unix) {
            let paused = paused.local_addr().unwrap().port();
            let address = full.local_addr().unwrap();
            let wait = Duration::from_millis(200);
            while std::net::TcpStream::connect_timeout(&address, wait).is_ok() {}
            // "127.1" stands for another machine: only the system's resolver
            // knows better. One that does not react at all may be off.
            cases.extend([
                ("127.1", paused, true),
                ("127.0.0.1", address.port(), true),
                ("127.1", address.port(), false),
            ]);
        }
        let open = |(host, port, silent): (&'static str, u16, bool)| async move {
            let mut client = ConnectorClient::new();
            client.bind_instance("expected").unwrap();
            let error = client.open(host, port).await.unwrap_err();
            assert_eq!(error.code(), "connection_failed");
            assert_eq!(error.is_silence(), silent, "{host}: {error}");
            let start = format!("WebSocket connection failed: no answer from {host}:{port}");
            let rest = error.to_string();
            let rest = rest.strip_prefix(&start).expect(&start);
            assert_eq!(rest.ends_with("Try again"), silent, "{error}");
            assert_eq!(rest.is_empty(), !silent, "{error}");
        };
        futures_util::future::join_all(cases.into_iter().map(open)).await;
    }

    #[tokio::test]
    async fn explicit_disconnect_releases_every_waiter() {
        let (mut client, _rx) = queued_client();
        let (tx, result) = oneshot::channel();
        client
            .pending
            .lock()
            .unwrap()
            .insert("queued-id".into(), PendingRequest { tx });
        client.disconnect().await;
        assert!(!client.is_connected());
        let error = result.await.unwrap().unwrap_err();
        assert_eq!(error.code(), "outcome_unknown");
        assert!(error.to_string().contains("queued-id"));
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dropping_client_closes_socket_without_detached_writer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            match tokio::time::timeout(Duration::from_secs(1), socket.next()).await {
                Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => {}
                other => panic!("client drop must close the connection: {other:?}"),
            }
        });
        let mut client = ConnectorClient::new();
        client.connect("127.0.0.1", port).await.unwrap();
        drop(client);
        server.await.unwrap();
    }
}
