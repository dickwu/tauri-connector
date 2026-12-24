//! Embedded MCP HTTP server.
//!
//! `/mcp` is the Streamable HTTP endpoint: with a session after `initialize`,
//! and without one for requests that stand alone (2026-07-28). `/sse` and
//! `/message` remain as the legacy HTTP+SSE transport for older clients. With
//! `?tools=core` either one lists only the everyday tools.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::{ACCEPT, ALLOW, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use connector_client::mcp_protocol::{
    self, BoxFuture, HEADER_MISMATCH, INTERNAL_ERROR, INVALID_REQUEST, METHOD_NOT_FOUND, McpServer,
    Message, PARSE_ERROR, Request, STATELESS_VERSION,
};
use futures_util::future::join_all;
use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::bridge::Bridge;
use crate::mcp_tools;
use crate::state::PluginState;
use crate::workflow::resources::for_client;

const LEGACY_SSE_VERSION: &str = "2024-11-05";
/// What a client without an `MCP-Protocol-Version` header speaks, as later
/// versions of the protocol say.
const VERSION_WITHOUT_HEADER: &str = "2025-03-26";
const HEADER_MCP_SESSION_ID: &str = "mcp-session-id";
const HEADER_MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";
const HEADER_MCP_METHOD: &str = "mcp-method";
const HEADER_MCP_NAME: &str = "mcp-name";
/// Sessions that are idle for longer are forgotten.
const SESSION_IDLE_TTL_MS: u64 = 60 * 60 * 1000;

const ORIGIN_OR_FORMAT_REFUSED: i64 = -32000;
const SESSION_REFUSED: i64 = -32001;

/// A Streamable HTTP session.
#[derive(Debug, Clone, Copy)]
struct Session {
    version: &'static str,
    /// Its client ended it, so the id is refused from now on.
    deleted: bool,
    last_seen_ms: u64,
}

/// The clients on the legacy transport. Replies travel over a client's event
/// stream, and the channel to it closes with that stream.
type LegacySessions = Arc<StdMutex<HashMap<String, mpsc::UnboundedSender<String>>>>;

/// A request of a session, on either transport.
struct InFlight {
    session: String,
    id: Value,
    /// Dropped when the client cancels the request. The other end goes with
    /// the handler.
    cancel: oneshot::Sender<()>,
}

/// Shared state for the embedded MCP HTTP server.
#[derive(Clone)]
pub struct McpState {
    bridge: Bridge,
    plugin_state: PluginState,
    app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
    sessions: Arc<StdMutex<HashMap<String, Session>>>,
    legacy_sessions: LegacySessions,
    in_flight: Arc<StdMutex<Vec<InFlight>>>,
}

impl McpState {
    fn new(
        bridge: Bridge,
        plugin_state: PluginState,
        app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
    ) -> Self {
        Self {
            bridge,
            plugin_state,
            app_handle,
            sessions: Arc::default(),
            legacy_sessions: Arc::default(),
            in_flight: Arc::default(),
        }
    }
}

/// Start the embedded MCP HTTP server.
///
/// Returns the port it's listening on.
pub async fn start(
    bind_address: &str,
    port_plan: &connector_client::ports::PortPlan,
    bridge: Bridge,
    plugin_state: PluginState,
    app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
) -> Result<u16, String> {
    let (std_listener, port) = crate::net::bind_plan(bind_address, port_plan)
        .map_err(|e| format!("MCP bind failed: {e}"))?;

    let app = router(McpState::new(bridge, plugin_state, app_handle));

    let listener = tokio::net::TcpListener::from_std(std_listener)
        .map_err(|e| format!("MCP bind failed: {e}"))?;

    println!(
        "[connector][mcp] HTTP server listening on {bind_address}:{port} (/mcp Streamable HTTP, /sse legacy)"
    );

    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!("[connector][mcp] Server error: {e}");
        }
    });

    Ok(port)
}

fn router(state: McpState) -> Router {
    Router::new()
        .route(
            "/mcp",
            get(streamable_get)
                .post(streamable_post)
                .delete(streamable_delete),
        )
        .route("/sse", get(legacy_sse_get))
        .route("/message", post(legacy_message_post))
        .with_state(state)
}

/// The app as one client sees it.
#[derive(Clone)]
struct Server {
    state: McpState,
    /// List only the everyday tools.
    core: bool,
}

impl Server {
    fn new(state: McpState, query: &HashMap<String, String>) -> Self {
        let core = query.get("tools").is_some_and(|tools| tools == "core");
        Self { state, core }
    }
}

/// `_meta` key naming the app that owns this MCP endpoint, so `doctor` can
/// tell when `.mcp.json` points at another app's port (0.17.5+).
const APP_META_KEY: &str = "dev.tauri-connector/app";

impl McpServer for Server {
    fn tools(&self) -> Value {
        let mut list = mcp_tools::tool_definitions();
        if self.core {
            crate::mcp_tool_schema::keep_core_tools(&mut list);
        }
        list
    }

    fn instructions(&self) -> String {
        crate::mcp_tool_schema::server_instructions(self.core)
    }

    /// Which app this is. Left out when the host set a workflow token, because
    /// identity is then an authenticated read.
    fn meta(&self) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async {
            if self.state.plugin_state.workflow.token_configured() {
                return None;
            }
            let app = self.state.app_handle.lock().await;
            let identity = crate::identity::app_identity(app.as_ref()?);
            Some(json!({ APP_META_KEY: app_meta(&identity) }))
        })
    }

    fn call_tool<'a>(&'a self, name: &'a str, arguments: &'a Value) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            let state = &self.state;
            // Clone the handle out so the lock is not held across tool
            // execution — batch_actions runs tools concurrently.
            let app = state.app_handle.lock().await.clone();
            mcp_tools::call_tool(
                name,
                arguments,
                &state.bridge,
                app.as_ref(),
                &state.plugin_state,
            )
            .await
        })
    }
}

fn app_meta(identity: &Value) -> Value {
    json!({
        "appId": identity["appId"],
        "appName": identity["appName"],
        "pid": identity["pid"],
        "pluginVersion": identity["pluginVersion"],
        "projectName": identity["projectName"],
        "projectRoot": identity["projectRoot"],
    })
}

/// GET /mcp. This server has nothing to send on its own, so it offers no
/// stream; the legacy `endpoint` event must not appear here.
async fn streamable_get(headers: HeaderMap) -> Result<AxumResponse, Refusal> {
    check_origin(&headers)?;
    Ok((StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "POST, DELETE")]).into_response())
}

/// POST /mcp: one JSON-RPC message, or a batch.
async fn streamable_post(
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<McpState>,
    body: String,
) -> Result<AxumResponse, Refusal> {
    check_origin(&headers)?;
    check_content_type(&headers)?;
    check_accept(&headers)?;
    let body = parse(&body).map_err(bad_request)?;
    let server = Server::new(state, &query);
    let version = header_value(&headers, HEADER_MCP_PROTOCOL_VERSION);
    let stateless = version.as_deref() == Some(STATELESS_VERSION);

    if let (Value::Array(messages), false) = (&body, stateless) {
        let (id, version) = server.state.session(&headers, &Value::Null)?;
        let messages = mcp_protocol::read_batch(messages, Some(version)).map_err(bad_request)?;
        let replies = answer_all(&server, &id, version, messages).await;
        return Ok(match replies.is_empty() {
            true => StatusCode::ACCEPTED.into_response(),
            false => in_session(&id, version, &Value::Array(replies)),
        });
    }

    let request = match mcp_protocol::read(&body).map_err(bad_request)? {
        Message::Request(request) => request,
        message => {
            if !stateless {
                let (id, _) = server.state.session(&headers, &Value::Null)?;
                server.state.note(&id, &message);
            }
            return Ok(StatusCode::ACCEPTED.into_response());
        }
    };
    let initialize = request.method == "initialize";
    if mcp_protocol::stands_alone(&request.method, &request.params) || stateless && !initialize {
        return answer_alone(server, &headers, request).await;
    }
    let (id, version) = if initialize {
        server.state.begin_session(&request.params)
    } else {
        server.state.session(&headers, &request.id)?
    };
    let reply = answer_in_session(server, &id, version, request).await;
    Ok(in_session(&id, version, &reply))
}

/// The reply to a request of a session.
async fn answer_in_session(
    server: Server,
    session: &str,
    version: &'static str,
    request: Request,
) -> Value {
    let cancelled = server.state.cancelled(session, &request.id);
    let request_id = request.id.clone();
    let answer = async move { mcp_protocol::answer(&server, Some(version), &request).await };
    let (Ok(reply) | Err(reply)) = finish(request_id, cancelled, answer).await;
    reply
}

/// Answer a request that stands alone. Its headers repeat a part of the body,
/// so that whoever stands between can route it without reading that.
async fn answer_alone(
    server: Server,
    headers: &HeaderMap,
    request: Request,
) -> Result<AxumResponse, Refusal> {
    let Request { id, method, params } = &request;
    let repeats = |header: &str, value: Option<&str>| {
        let sent = header_value(headers, header);
        if sent.as_deref() == value {
            return Ok(());
        }
        let sent = sent.map_or("missing or unreadable".into(), |sent| format!("'{sent}'"));
        let value = value.unwrap_or_default();
        let message = format!("Header mismatch: {header} is {sent}, the body says '{value}'");
        Err(refuse(
            StatusCode::BAD_REQUEST,
            id,
            HEADER_MISMATCH,
            &message,
        ))
    };
    // First the version, because it says which other headers there must be.
    if let Some(version) = mcp_protocol::named_version(params).and_then(Value::as_str) {
        repeats(HEADER_MCP_PROTOCOL_VERSION, Some(version))?;
    }
    mcp_protocol::check_stateless(&request).map_err(bad_request)?;
    repeats(HEADER_MCP_METHOD, Some(method))?;
    if method == "tools/call" {
        repeats(HEADER_MCP_NAME, params["name"].as_str())?;
    }
    let request_id = id.clone();
    let answer = async move { mcp_protocol::answer_stateless(&server, &request).await };
    // Its client cancels a request by closing the connection.
    let never = std::future::pending::<()>();
    let (Ok(reply) | Err(reply)) = finish(request_id, never, answer).await;
    let status = if reply["error"]["code"] == METHOD_NOT_FOUND {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    Ok(json_response(status, &reply))
}

/// DELETE /mcp: the client ends its session.
async fn streamable_delete(
    headers: HeaderMap,
    State(state): State<McpState>,
) -> Result<StatusCode, Refusal> {
    check_origin(&headers)?;
    let id = session_id(&headers, &Value::Null)?;
    let ended = Session {
        version: VERSION_WITHOUT_HEADER,
        deleted: true,
        last_seen_ms: now_ms(),
    };
    match state.sessions.lock().unwrap().insert(id, ended) {
        Some(session) if session.deleted => Err(session_deleted(&Value::Null)),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}

/// The replies to the requests among `messages`, which run side by side.
async fn answer_all(
    server: &Server,
    session: &str,
    version: &'static str,
    messages: Vec<Result<Message, Value>>,
) -> Vec<Value> {
    let answers = messages.into_iter().map(async |message| match message {
        Ok(Message::Request(request)) => {
            Some(answer_in_session(server.clone(), session, version, request).await)
        }
        Ok(message) => {
            server.state.note(session, &message);
            None
        }
        Err(reply) => Some(reply),
    });
    join_all(answers).await.into_iter().flatten().collect()
}

/// Run `work` to its end even if the client disconnects: axum then drops the
/// handler, and a command must not stop halfway. What has not begun is given up
/// then, and also once `cancelled` resolves: a command that waits for its
/// lease, or the rest of a batch. `Err` is the reply to `request_id` when
/// `work` panics.
async fn finish<T: Send + 'static>(
    request_id: Value,
    cancelled: impl Future,
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, Value> {
    let (wanted, client) = watch::channel(());
    let mut work = tokio::spawn(for_client(client, work));
    let done = tokio::select! {
        done = &mut work => done,
        _ = cancelled => {
            drop(wanted);
            work.await
        }
    };
    done.map_err(|error| {
        let message = format!("The request failed: {error}");
        mcp_protocol::error(request_id, INTERNAL_ERROR, message)
    })
}

/// GET /sse - legacy SSE event stream for older MCP clients.
async fn legacy_sse_get(
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<McpState>,
) -> Result<AxumResponse, Refusal> {
    check_origin(&headers)?;
    let id = uuid::Uuid::new_v4().to_string();
    let mut endpoint = format!("/message?sessionId={id}");
    let sessions = state.legacy_sessions.clone();
    if Server::new(state, &query).core {
        endpoint.push_str("&tools=core");
    }
    let (replies, received) = mpsc::unbounded_channel::<String>();
    sessions.lock().unwrap().insert(id.clone(), replies);
    // Goes with the stream, which axum drops when the client disconnects.
    let guard = LegacySessionGuard { id, sessions };

    // First event: tell the client where to POST
    let endpoint_event = stream::once(async move {
        Ok::<_, Infallible>(Event::default().event("endpoint").data(endpoint))
    });

    // Subsequent events: JSON-RPC responses
    let response_stream = UnboundedReceiverStream::new(received).map(move |data| {
        let _ = &guard;
        Ok::<_, Infallible>(Event::default().event("message").data(data))
    });

    Ok(Sse::new(endpoint_event.chain(response_stream))
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// POST /message?sessionId=xxx - legacy HTTP+SSE JSON-RPC request endpoint.
/// Acknowledges the message; the reply follows over the event stream.
async fn legacy_message_post(
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<McpState>,
    body: String,
) -> Result<StatusCode, Refusal> {
    check_origin(&headers)?;
    let session = query.get("sessionId").and_then(|id| {
        let sessions = state.legacy_sessions.lock().unwrap();
        Some((id, sessions.get(id)?.clone()))
    });
    let Some((id, replies)) = session else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            &Value::Null,
            SESSION_REFUSED,
            "Unknown or missing legacy SSE sessionId",
        ));
    };
    let server = Server::new(state, &query);
    match parse(&body).and_then(|body| mcp_protocol::read(&body)) {
        Ok(Message::Request(request)) => {
            let cancelled = server.state.cancelled(id, &request.id);
            tokio::spawn(async move {
                let request_id = request.id.clone();
                let gone = async {
                    tokio::select! {
                        _ = cancelled => {}
                        () = replies.closed() => {}
                    }
                };
                let answer = async move { answer_legacy(&server, request).await };
                let (Ok(reply) | Err(reply)) = finish(request_id, gone, answer).await;
                // Fails when the client is gone.
                let _ = replies.send(reply.to_string());
            });
        }
        Ok(message) => server.state.note(id, &message),
        Err(reply) => {
            let _ = replies.send(reply.to_string());
        }
    }
    Ok(StatusCode::ACCEPTED)
}

/// The reply to a request on the legacy transport.
async fn answer_legacy(server: &Server, request: Request) -> Value {
    if request.method == "initialize" {
        // Whatever the client asks for, this transport has only one version.
        let result = json!({
            "protocolVersion": LEGACY_SSE_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "tauri-connector", "version": env!("CARGO_PKG_VERSION") }
        });
        return mcp_protocol::success(request.id, result);
    }
    mcp_protocol::answer(server, Some(LEGACY_SSE_VERSION), &request).await
}

/// Unregisters a legacy session when its event stream is dropped.
struct LegacySessionGuard {
    id: String,
    sessions: LegacySessions,
}

impl Drop for LegacySessionGuard {
    fn drop(&mut self) {
        self.sessions.lock().unwrap().remove(&self.id);
    }
}

impl McpState {
    /// A new session, and the version agreed on.
    fn begin_session(&self, params: &Value) -> (String, &'static str) {
        let id = uuid::Uuid::new_v4().to_string();
        let version = mcp_protocol::negotiate(params);
        let now = now_ms();
        let session = Session {
            version,
            deleted: false,
            last_seen_ms: now,
        };
        let mut sessions = self.sessions.lock().unwrap();
        forget_idle(&mut sessions, now);
        sessions.insert(id.clone(), session);
        (id, version)
    }

    /// The session that a request belongs to. An unknown id is accepted too:
    /// it is from before the app restarted, or was idle for long, and the
    /// version is all there is to know about a session.
    fn session(
        &self,
        headers: &HeaderMap,
        request_id: &Value,
    ) -> Result<(String, &'static str), Refusal> {
        let asked = match headers.get(HEADER_MCP_PROTOCOL_VERSION) {
            Some(version) => {
                let version = String::from_utf8_lossy(version.as_bytes());
                let unsupported =
                    || mcp_protocol::unsupported_version(request_id.clone(), &version);
                let known = mcp_protocol::known_version(&version).ok_or_else(unsupported);
                Some(known.map_err(bad_request)?)
            }
            None => None,
        };
        let id = session_id(headers, request_id)?;
        let now = now_ms();
        let mut sessions = self.sessions.lock().unwrap();
        forget_idle(&mut sessions, now);
        let session = sessions.entry(id.clone()).or_insert(Session {
            version: asked.unwrap_or(VERSION_WITHOUT_HEADER),
            deleted: false,
            last_seen_ms: now,
        });
        if session.deleted {
            return Err(session_deleted(request_id));
        }
        if asked.is_some_and(|version| version != session.version) {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                request_id,
                INVALID_REQUEST,
                "MCP-Protocol-Version header does not match session protocolVersion",
            ));
        }
        session.last_seen_ms = now;
        Ok((id, session.version))
    }

    /// Resolves when the client of `session` cancels this request.
    fn cancelled(&self, session: &str, request_id: &Value) -> oneshot::Receiver<()> {
        let (cancel, cancelled) = oneshot::channel();
        let mut in_flight = self.in_flight.lock().unwrap();
        in_flight.retain(|request| !request.cancel.is_closed());
        in_flight.push(InFlight {
            session: session.into(),
            id: request_id.clone(),
            cancel,
        });
        cancelled
    }

    /// Act on a message that gets no reply.
    fn note(&self, session: &str, message: &Message) {
        if let Message::Notification { method, params } = message
            && method == "notifications/cancelled"
        {
            let mut in_flight = self.in_flight.lock().unwrap();
            in_flight
                .retain(|request| request.session != session || request.id != params["requestId"]);
        }
    }
}

fn forget_idle(sessions: &mut HashMap<String, Session>, now: u64) {
    sessions.retain(|_, session| now.saturating_sub(session.last_seen_ms) <= SESSION_IDLE_TTL_MS);
}

fn session_id(headers: &HeaderMap, request_id: &Value) -> Result<String, Refusal> {
    let refuse = |message| {
        refuse(
            StatusCode::BAD_REQUEST,
            request_id,
            SESSION_REFUSED,
            message,
        )
    };
    let Some(id) = headers.get(HEADER_MCP_SESSION_ID) else {
        return Err(refuse("Missing MCP-Session-Id header"));
    };
    match id.to_str() {
        Ok(id) if is_visible_ascii(id) => Ok(id.to_string()),
        _ => Err(refuse("Invalid MCP-Session-Id header")),
    }
}

fn session_deleted(request_id: &Value) -> Refusal {
    refuse(
        StatusCode::NOT_FOUND,
        request_id,
        SESSION_REFUSED,
        "This MCP session was deleted; initialize a new one",
    )
}

/// The value of a header; `None` if it is missing or unreadable. A name can be
/// in Base64, for names that are not plain ASCII.
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?.trim_matches([' ', '\t']);
    let encoded = value
        .strip_prefix("=?base64?")
        .and_then(|value| value.strip_suffix("?="));
    match encoded {
        Some(encoded) if name == HEADER_MCP_NAME => {
            String::from_utf8(BASE64.decode(encoded).ok()?).ok()
        }
        _ => Some(value.into()),
    }
}

fn check_origin(headers: &HeaderMap) -> Result<(), Refusal> {
    let Some(origin) = headers.get("origin") else {
        return Ok(());
    };
    if origin.to_str().is_ok_and(|origin| {
        origin.starts_with("http://127.0.0.1:")
            || origin.starts_with("http://localhost:")
            || origin == "tauri://localhost"
    }) {
        Ok(())
    } else {
        Err(refuse(
            StatusCode::FORBIDDEN,
            &Value::Null,
            ORIGIN_OR_FORMAT_REFUSED,
            "Origin not allowed",
        ))
    }
}

fn check_accept(headers: &HeaderMap) -> Result<(), Refusal> {
    let Some(value) = headers.get(ACCEPT).and_then(|v| v.to_str().ok()) else {
        eprintln!("[connector][mcp] POST /mcp missing Accept header; allowing for compatibility");
        return Ok(());
    };

    if accept_contains(value, "application/json") && accept_contains(value, "text/event-stream") {
        Ok(())
    } else {
        Err(refuse(
            StatusCode::NOT_ACCEPTABLE,
            &Value::Null,
            ORIGIN_OR_FORMAT_REFUSED,
            "Accept must include application/json and text/event-stream",
        ))
    }
}

fn check_content_type(headers: &HeaderMap) -> Result<(), Refusal> {
    let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let media_type = content_type.and_then(|value| value.split(';').next());
    if media_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json")) {
        Ok(())
    } else {
        Err(refuse(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &Value::Null,
            ORIGIN_OR_FORMAT_REFUSED,
            "Content-Type must be application/json",
        ))
    }
}

fn accept_contains(header: &str, expected: &str) -> bool {
    header.split(',').any(|part| {
        let token = part
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        token == expected || token == "*/*"
    })
}

fn is_visible_ascii(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `Err` is the reply to a body that is not JSON.
fn parse(body: &str) -> Result<Value, Value> {
    serde_json::from_str(body)
        .map_err(|e| mcp_protocol::error(Value::Null, PARSE_ERROR, format!("Parse error: {e}")))
}

/// A request that is refused with an HTTP status, and the JSON-RPC error that
/// says why.
#[derive(Debug)]
struct Refusal(StatusCode, Value);

impl IntoResponse for Refusal {
    fn into_response(self) -> AxumResponse {
        json_response(self.0, &self.1)
    }
}

fn bad_request(reply: Value) -> Refusal {
    Refusal(StatusCode::BAD_REQUEST, reply)
}

fn refuse(status: StatusCode, request_id: &Value, code: i64, message: &str) -> Refusal {
    let reply = mcp_protocol::error(request_id.clone(), code, message);
    Refusal(status, reply)
}

fn json_response(status: StatusCode, body: &Value) -> AxumResponse {
    let content_type = [(CONTENT_TYPE, "application/json")];
    (status, content_type, body.to_string()).into_response()
}

fn in_session(id: &str, version: &'static str, reply: &Value) -> AxumResponse {
    let mut response = json_response(StatusCode::OK, reply);
    let headers = response.headers_mut();
    if let Ok(id) = HeaderValue::from_str(id) {
        headers.insert(HeaderName::from_static(HEADER_MCP_SESSION_ID), id);
    }
    headers.insert(
        HeaderName::from_static(HEADER_MCP_PROTOCOL_VERSION),
        HeaderValue::from_static(version),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, BodyDataStream, to_bytes};
    use axum::http::{Method, Request};
    use std::time::Duration;
    use tower::ServiceExt;

    /// A call that every session can make: it fails, with a report.
    const TOOL_CALL: (&str, &str) = (
        "tools/call",
        r#"{"name":"webview_select_element","arguments":{"action":"get","pickerId":"missing"}}"#,
    );

    fn test_state() -> McpState {
        let bridge = Bridge::start().expect("bridge starts");
        let log_dir =
            std::env::temp_dir().join(format!("tauri-connector-mcp-test-{}", uuid::Uuid::new_v4()));
        let plugin_state = PluginState::new(log_dir).expect("plugin state");
        McpState::new(bridge, plugin_state, Arc::default())
    }

    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        /// Null when empty.
        body: Value,
    }

    impl Reply {
        fn error_code(&self) -> i64 {
            self.body["error"]["code"].as_i64().unwrap_or_default()
        }
    }

    /// An HTTP client. It repeats the headers of its session.
    #[derive(Clone)]
    struct Client {
        app: Router,
        uri: String,
        headers: HeaderMap,
    }

    impl Client {
        fn new(state: McpState, uri: &str) -> Self {
            let mut client = Self {
                app: router(state),
                uri: uri.into(),
                headers: HeaderMap::new(),
            };
            client.set(CONTENT_TYPE.as_str(), "application/json");
            client.set(ACCEPT.as_str(), "application/json, text/event-stream");
            client
        }

        fn set(&mut self, name: &'static str, value: &str) {
            let value = HeaderValue::from_str(value).unwrap();
            self.headers.insert(name, value);
        }

        async fn send(&self, method: Method, body: &str) -> Reply {
            let mut request = Request::new(Body::from(body.to_string()));
            *request.method_mut() = method;
            *request.uri_mut() = self.uri.parse().unwrap();
            *request.headers_mut() = self.headers.clone();
            let response = self.app.clone().oneshot(request).await.unwrap();
            let (status, headers) = (response.status(), response.headers().clone());
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body = match body.is_empty() {
                true => Value::Null,
                false => serde_json::from_slice(&body).unwrap(),
            };
            Reply {
                status,
                headers,
                body,
            }
        }

        async fn post(&self, message: Value) -> Reply {
            self.send(Method::POST, &message.to_string()).await
        }

        async fn request(&self, method: &str, params: Value) -> Reply {
            self.post(json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
                .await
        }

        /// Take back the request with this id.
        async fn cancel(&self, id: u64) {
            let reply = self
                .post(
                    json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": {"requestId": id}}),
                )
                .await;
            assert_eq!(
                (reply.status, reply.body),
                (StatusCode::ACCEPTED, Value::Null)
            );
        }

        async fn call_tool(&self) -> Reply {
            let (method, params) = TOOL_CALL;
            self.request(method, serde_json::from_str(params).unwrap())
                .await
        }

        /// Send a request as 2026-07-28 has them, with metadata and the headers
        /// that repeat it.
        async fn ask(&mut self, method: &str, params: Value) -> Reply {
            self.set(HEADER_MCP_PROTOCOL_VERSION, STATELESS_VERSION);
            self.set(HEADER_MCP_METHOD, method);
            self.headers.remove(HEADER_MCP_NAME);
            if let Some(name) = params["name"].as_str() {
                self.set(HEADER_MCP_NAME, name);
            }
            self.request(method, alone(params)).await
        }

        /// Returns the `initialize` result.
        async fn initialize(&mut self, version: &str) -> Value {
            let params = json!({"protocolVersion": version, "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}});
            let reply = self.request("initialize", params).await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
            for name in [HEADER_MCP_SESSION_ID, HEADER_MCP_PROTOCOL_VERSION] {
                self.set(name, reply.headers[name].to_str().unwrap());
            }
            reply.body["result"].clone()
        }
    }

    /// `params` with the metadata that every request of 2026-07-28 brings.
    fn alone(mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": STATELESS_VERSION,
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        params
    }

    #[tokio::test]
    async fn every_version_completes_its_handshake() {
        let state = test_state();
        for version in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
            let mut client = Client::new(state.clone(), "/mcp");
            let result = client.initialize(version).await;
            assert_eq!(result["protocolVersion"], version);
            assert_eq!(client.headers[HEADER_MCP_PROTOCOL_VERSION], version);
            assert_eq!(
                result["capabilities"],
                json!({"tools": {"listChanged": false}})
            );
            assert_eq!(result["serverInfo"]["name"], "tauri-connector");
            assert_eq!(result["serverInfo"]["title"], "Tauri Connector");
            let instructions = result["instructions"].as_str().unwrap();
            assert!(instructions.contains("webview_dom_snapshot"));

            let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            let reply = client.post(initialized).await;
            assert_eq!(reply.status, StatusCode::ACCEPTED);
            assert_eq!(reply.body, Value::Null);
            let reply = client.request("ping", json!({})).await;
            assert_eq!(reply.body, json!({"jsonrpc": "2.0", "id": 7, "result": {}}));
            let reply = client.request("tools/list", json!({})).await;
            assert_eq!(reply.body["result"]["tools"].as_array().unwrap().len(), 47);
            let reply = client.request("resources/list", json!({})).await;
            assert_eq!((reply.status, reply.error_code()), (StatusCode::OK, -32601));

            let result = &client.call_tool().await.body["result"];
            assert_eq!(result["isError"], true, "{version}: {result}");
            assert_eq!(result["content"][0]["type"], "text");
            assert_eq!(
                result.get("structuredContent").is_some(),
                version >= "2025-06-18",
                "{version}"
            );

            let ended = client.send(Method::DELETE, "").await;
            assert_eq!(ended.status, StatusCode::NO_CONTENT);
            for reply in [
                client.request("ping", json!({})).await,
                client.send(Method::DELETE, "").await,
            ] {
                assert_eq!(reply.status, StatusCode::NOT_FOUND);
                assert_eq!(reply.error_code(), -32001);
            }
        }
    }

    #[tokio::test]
    async fn an_unknown_version_is_answered_with_the_newest() {
        let mut client = Client::new(test_state(), "/mcp");
        client.set(HEADER_MCP_PROTOCOL_VERSION, "2099-01-01");
        // Only `initialize` negotiates.
        client.set(HEADER_MCP_SESSION_ID, "some-session");
        let reply = client.request("ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.error_code(), -32022);
        assert_eq!(reply.body["error"]["data"]["requested"], "2099-01-01");
        let result = client.initialize("2099-01-01").await;
        assert_eq!(result["protocolVersion"], "2025-11-25");
        assert_eq!(client.headers[HEADER_MCP_PROTOCOL_VERSION], "2025-11-25");
        assert_eq!(client.call_tool().await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_session_goes_on_after_the_app_restarted() {
        let mut client = Client::new(test_state(), "/mcp");
        client.initialize("2025-06-18").await;
        client.app = router(test_state());
        let reply = client.call_tool().await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert!(reply.body["result"].get("structuredContent").is_some());
        assert_eq!(
            reply.headers[HEADER_MCP_SESSION_ID],
            client.headers[HEADER_MCP_SESSION_ID]
        );
        client.set(HEADER_MCP_PROTOCOL_VERSION, "2025-11-25");
        let reply = client.request("ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);

        // Without the header it can only be the version that had none.
        client.app = router(test_state());
        client.headers.remove(HEADER_MCP_PROTOCOL_VERSION);
        let reply = client.call_tool().await;
        assert_eq!(reply.headers[HEADER_MCP_PROTOCOL_VERSION], "2025-03-26");
        assert!(reply.body["result"].get("structuredContent").is_none());

        // One that its client ended does not come back.
        client.app = router(test_state());
        let ended = client.send(Method::DELETE, "").await;
        assert_eq!(ended.status, StatusCode::NO_CONTENT);
        let reply = client.request("ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);

        client.set(HEADER_MCP_SESSION_ID, "not an id");
        let reply = client.request("ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        client.headers.remove(HEADER_MCP_SESSION_ID);
        let reply = client.request("ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["id"], 7);
    }

    #[test]
    fn idle_sessions_are_forgotten() {
        let now = SESSION_IDLE_TTL_MS * 3;
        let session = |last_seen_ms| Session {
            version: VERSION_WITHOUT_HEADER,
            deleted: true,
            last_seen_ms,
        };
        let mut sessions = HashMap::from([
            ("stale".to_string(), session(0)),
            ("active".to_string(), session(now - SESSION_IDLE_TTL_MS)),
        ]);
        forget_idle(&mut sessions, now);
        assert_eq!(sessions.keys().collect::<Vec<_>>(), ["active"]);
    }

    #[tokio::test]
    async fn batches_are_answered_where_the_version_has_them() {
        let batch = json!([
            {"jsonrpc": "2.0", "id": "a", "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": "b", "method": "tools/list"},
            {"jsonrpc": "2.0", "id": "c", "method": "initialize", "params": {}},
        ]);
        let mut client = Client::new(test_state(), "/mcp");
        client.initialize("2025-03-26").await;
        let reply = client.post(batch.clone()).await;
        assert_eq!(reply.status, StatusCode::OK);
        let replies = reply.body.as_array().unwrap();
        let ids: Vec<_> = replies.iter().map(|reply| &reply["id"]).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(replies[1]["result"]["tools"].is_array());
        assert_eq!(replies[2]["error"]["code"], -32600);
        let reply = client.post(json!([batch[1]])).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED);
        assert_eq!(reply.body, Value::Null);
        assert_eq!(client.post(json!([])).await.error_code(), -32600);

        client.initialize("2025-06-18").await;
        let reply = client.post(batch).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.error_code(), -32600);
        let reply = client.send(Method::POST, "{").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.error_code(), -32700);
    }

    #[tokio::test]
    async fn a_command_finishes_after_its_client_disconnected() {
        let state = test_state();
        let mut client = Client::new(state.clone(), "/mcp");
        client.initialize("2025-11-25").await;
        // The call waits for the handle, so it is under way for sure.
        let busy = state.app_handle.lock().await;
        let call = client.request("tools/call", json!({"name": "debug_mark"}));
        let left = tokio::time::timeout(Duration::from_millis(100), call).await;
        assert!(left.is_err(), "the call still ran when the client left");
        drop(busy);
        for _ in 0..200 {
            if !state.plugin_state.debug_marks.lock().await.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the command stopped with its client");
    }

    /// Also what 2026-07-28 requires, #cancellation in
    /// basic/transports/streamable-http: a closed connection "MUST be treated by
    /// the server as cancellation of that request".
    #[tokio::test]
    async fn a_waiting_command_is_given_up_when_its_client_disconnects() {
        let call = json!({"name": "webview_execute_js", "arguments": {"script": "1"}});
        for stateless in [false, true] {
            let state = test_state();
            let leases = &state.plugin_state.workflow.resources;
            let ran = || leases.last_exclusive(&["backend"]).is_some();
            let mut client = Client::new(state.clone(), "/mcp");
            if !stateless {
                client.initialize("2025-11-25").await;
            }
            for leaves in [true, false] {
                let busy = leases.try_acquire(vec!["ui/window/main".to_string()]);
                let sent = async {
                    match stateless {
                        true => client.ask("tools/call", call.clone()).await,
                        false => client.request("tools/call", call.clone()).await,
                    }
                };
                let mut sent = Box::pin(sent);
                let waits = tokio::time::timeout(Duration::from_millis(100), &mut sent).await;
                assert!(waits.is_err() && !ran(), "the window is busy");
                if leaves {
                    drop(sent);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    drop(busy);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    assert!(!ran(), "stateless: {stateless}");
                } else {
                    drop(busy);
                    while !ran() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_cancelled_command_does_not_run_once_its_window_is_free() {
        let state = test_state();
        let leases = &state.plugin_state.workflow.resources;
        let mut client = Client::new(state.clone(), "/mcp");
        client.initialize("2025-11-25").await;
        let busy = leases.try_acquire(vec!["ui/window/main".to_string()]);
        let script = json!({"name": "webview_execute_js", "arguments": {"script": "1"}});
        let mut sent = Box::pin(client.request("tools/call", script));
        let waits = tokio::time::timeout(Duration::from_millis(100), &mut sent).await;
        assert!(waits.is_err(), "the window is busy");
        client.cancel(7).await;
        let reply = tokio::time::timeout(Duration::from_secs(5), sent).await;
        let result = &reply.expect("it waits no longer").body["result"];
        let outcome = &result["structuredContent"]["outcome"];
        assert_eq!(outcome["error"]["code"], "cancelled_before_dispatch");
        assert_eq!(outcome["execution"], "not_dispatched");
        drop(busy);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(leases.last_exclusive(&["backend"]).is_none(), "it ran");
    }

    /// The next script that a page is sent.
    async fn next_script(page: &mut mpsc::UnboundedReceiver<String>) -> Value {
        let script = tokio::time::timeout(Duration::from_secs(5), page.recv()).await;
        serde_json::from_str(&script.expect("a script arrives").unwrap()).unwrap()
    }

    /// Clients cancel with a notification, and since 2026-07-28 by closing the
    /// connection. An older client that is gone cannot read the report either.
    #[tokio::test]
    async fn a_batch_stops_when_its_client_gives_it_up() {
        let click = json!({"tool": "webview_interact",
            "args": {"action": "click", "selector": "#next"}});
        let batch = json!({"name": "batch_actions",
            "arguments": {"stopOnError": false, "actions": [click, click, click, click]}});
        let message = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": batch});
        for (version, cancels) in [
            (STATELESS_VERSION, false),
            ("2025-11-25", false),
            ("2025-11-25", true),
            ("2025-03-26", false),
            ("2025-03-26", true),
            (LEGACY_SSE_VERSION, false),
            (LEGACY_SSE_VERSION, true),
        ] {
            let case = format!("{version}, cancels: {cancels}");
            let (bridge, mut page) = crate::bridge::test_queued_bridge().await;
            let state = McpState {
                bridge: bridge.clone(),
                ..test_state()
            };
            let clicked = async |script: Value| {
                let result = json!({"action": "click", "found": true, "applied": true});
                let reply = json!({"id": script["id"], "result": result});
                crate::bridge::test_page_message(&bridge, reply).await;
            };
            let mut client = Client::new(state.clone(), "/mcp");
            client.initialize("2025-11-25").await;
            let other = client.clone();
            let (batch, message) = (batch.clone(), message.clone());
            let sent = match version {
                STATELESS_VERSION => {
                    let mut client = Client::new(state.clone(), "/mcp");
                    tokio::spawn(async move { client.ask("tools/call", batch).await.body })
                }
                LEGACY_SSE_VERSION => {
                    let mut events;
                    (events, client) = open_legacy(&state, "/sse").await;
                    let client = client.clone();
                    tokio::spawn(async move {
                        client.post(message).await;
                        next_message(&mut events).await
                    })
                }
                _ => {
                    client = Client::new(state.clone(), "/mcp");
                    client.initialize(version).await;
                    let client = client.clone();
                    tokio::spawn(async move {
                        match version {
                            "2025-03-26" => client.post(json!([message])).await.body[0].take(),
                            _ => client.post(message).await.body,
                        }
                    })
                }
            };

            let first = next_script(&mut page).await;
            // Another request, and the request of another client.
            client.cancel(8).await;
            other.cancel(7).await;
            clicked(first).await;
            let second = next_script(&mut page).await;
            let report = if cancels {
                client.cancel(7).await;
                clicked(second).await;
                sent.await.ok()
            } else {
                sent.abort();
                assert!(sent.await.is_err(), "{case}");
                clicked(second).await;
                None
            };
            let third = tokio::time::timeout(Duration::from_millis(100), page.recv()).await;
            assert!(third.is_err(), "{case}: {third:?}");
            // What ran stays in the report.
            if let Some(reply) = report {
                let report = reply["result"]["content"][0]["text"].as_str().unwrap();
                let report: Value = serde_json::from_str(report).unwrap();
                assert_eq!(report["succeeded"], 2, "{case}: {report}");
                for action in [&report["logs"][2], &report["logs"][3]] {
                    let outcome = &action["outcome"];
                    assert_eq!(outcome["execution"], "not_dispatched", "{case}");
                    assert_eq!(outcome["error"]["code"], "cancelled_before_dispatch");
                }
            }
        }
    }

    // What 2026-07-28 requires of a server on HTTP, by the section of
    // modelcontextprotocol.io/specification/2026-07-28 that says so. A section
    // without a page is of basic/transports/streamable-http. What holds for
    // every transport is tested in connector-client's `mcp_protocol`.

    /// basic#statelessness: "Servers MUST NOT rely on prior requests".
    /// #earlier-streamable-http-revisions: a session id is ignored; "do not mint
    /// or echo session IDs".
    /// basic/versioning#backward-compatibility-with-initialization-based-versions:
    /// a server may "serve both eras concurrently on the same endpoint".
    #[tokio::test]
    async fn requests_need_no_session() {
        let state = test_state();
        let mut older = Client::new(state.clone(), "/mcp");
        older.initialize("2025-11-25").await;
        let others = older.headers[HEADER_MCP_SESSION_ID].to_str().unwrap();
        let mut client = Client::new(state.clone(), "/mcp");
        for session in [None, Some("unknown"), Some("not an id"), Some(others)] {
            if let Some(session) = session {
                client.set(HEADER_MCP_SESSION_ID, session);
            }
            let discovered = client.ask("server/discover", json!({})).await;
            let result = &discovered.body["result"];
            assert_eq!(result["supportedVersions"][0], STATELESS_VERSION);
            assert_eq!(
                result["capabilities"],
                json!({"tools": {"listChanged": false}})
            );
            let list = client.ask("tools/list", json!({})).await;
            let tools = list.body["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 47);
            let (method, params) = TOOL_CALL;
            let params = serde_json::from_str(params).unwrap();
            let called = client.ask(method, params).await;
            let result = &called.body["result"];
            assert_eq!(result["isError"], true, "{result}");
            assert!(result["structuredContent"].is_object());
            for reply in [discovered, list, called] {
                assert_eq!(reply.status, StatusCode::OK, "{session:?}");
                assert_eq!(reply.headers[CONTENT_TYPE], "application/json");
                assert_eq!(reply.body["result"]["resultType"], "complete");
                assert!(!reply.headers.contains_key(HEADER_MCP_SESSION_ID));
            }
            // #sending-messages: a notification gets "HTTP status code 202
            // Accepted with no body".
            let notification = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": 7}});
            let reply = client.post(notification).await;
            assert_eq!(reply.status, StatusCode::ACCEPTED);
            assert_eq!(reply.body, Value::Null);

            let result = &older.call_tool().await.body["result"];
            assert_eq!(result["isError"], true);
            assert!(result.get("resultType").is_none(), "{result}");
        }
        assert_eq!(state.sessions.lock().unwrap().len(), 1);
    }

    /// #server-validation: servers "MUST reject requests where the values
    /// specified in the headers do not match the corresponding values in the
    /// request body", and those without a header or with invalid characters in
    /// one: "400 Bad Request" and -32020.
    /// #value-encoding: servers "MUST decode an encoded Mcp-Name [...] before
    /// comparing it".
    /// #case-sensitivity: "Header values [...] are case-sensitive".
    #[tokio::test]
    async fn headers_must_repeat_the_body() {
        let tool = "get_setup_instructions";
        let in_base64 = |name: &str| format!("=?base64?{}?=", BASE64.encode(name));
        let encoded = in_base64(tool);
        assert!(encoded.contains("="), "it has padding to leave out");
        let unpadded = encoded.replace("==?=", "?=").replace("=?=", "?=");
        for (header, value, matches) in [
            (HEADER_MCP_PROTOCOL_VERSION, "2026-07-28", true),
            (HEADER_MCP_PROTOCOL_VERSION, "2025-11-25", false),
            (HEADER_MCP_PROTOCOL_VERSION, "2099-01-01", false),
            (HEADER_MCP_METHOD, "tools/list", false),
            (HEADER_MCP_METHOD, "Tools/Call", false),
            (HEADER_MCP_NAME, "bridge_status", false),
            (HEADER_MCP_NAME, "Get_Setup_Instructions", false),
            (HEADER_MCP_NAME, " get_setup_instructions\t", true),
            (HEADER_MCP_NAME, &encoded, true),
            (HEADER_MCP_NAME, &in_base64("bridge_status"), false),
            (HEADER_MCP_NAME, &unpadded, false),
            (HEADER_MCP_NAME, &encoded.replace("base64", "BASE64"), false),
            (HEADER_MCP_NAME, "=?base64?Z2V0*?=", false),
        ] {
            let mut client = Client::new(test_state(), "/mcp");
            client.ask("tools/call", json!({"name": tool})).await;
            client.set(header, value);
            let call = || client.request("tools/call", alone(json!({"name": tool})));
            let reply = call().await;
            if matches {
                assert_eq!(reply.status, StatusCode::OK, "{header}: {value}");
                assert!(reply.body["result"]["content"].is_array());
                continue;
            }
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{header}: {value}");
            assert_eq!(reply.error_code(), -32020, "{header}: {value}");
            assert_eq!(reply.body["id"], 7);
        }
        for header in [
            HEADER_MCP_PROTOCOL_VERSION,
            HEADER_MCP_METHOD,
            HEADER_MCP_NAME,
        ] {
            let unreadable = HeaderValue::from_bytes(b"\xff").unwrap();
            for value in [None, Some(unreadable)] {
                let mut client = Client::new(test_state(), "/mcp");
                client.ask("tools/call", json!({"name": tool})).await;
                client.headers.remove(header);
                client.headers.extend(value.map(|value| {
                    let header = HeaderName::from_static(header);
                    (header, value)
                }));
                let params = alone(json!({"name": tool}));
                let reply = client.request("tools/call", params).await;
                assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{header}");
                assert_eq!(reply.error_code(), -32020, "{header}");
            }
        }
        // A name that a header can only carry in Base64 matches, and is unknown.
        let mut client = Client::new(test_state(), "/mcp");
        client.ask("tools/call", json!({"name": tool})).await;
        client.set(HEADER_MCP_NAME, &in_base64("Grüße"));
        let params = alone(json!({"name": "Grüße"}));
        let reply = client.request("tools/call", params).await;
        assert_eq!(reply.error_code(), -32602, "{}", reply.body);
    }

    /// The HTTP status of each refusal.
    #[tokio::test]
    async fn refusals_have_the_status_that_clients_expect() {
        let mut client = Client::new(test_state(), "/mcp");
        // basic#_meta: "On HTTP, the response status MUST be 400 Bad Request."
        client.set(HEADER_MCP_PROTOCOL_VERSION, STATELESS_VERSION);
        let mut without_capabilities = alone(json!({}));
        let meta = without_capabilities["_meta"].as_object_mut().unwrap();
        meta.remove("io.modelcontextprotocol/clientCapabilities");
        for params in [json!({}), without_capabilities] {
            let reply = client.request("tools/list", params).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST);
            assert_eq!(reply.error_code(), -32602);
            assert_eq!(reply.body["id"], 7);
        }
        // #sending-messages: the body "MUST be a single JSON-RPC request or
        // notification".
        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let reply = client.post(json!([ping])).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.error_code(), -32600);
        // #protocol-version-header: an unknown version "MUST" get "400 Bad
        // Request and an UnsupportedProtocolVersionError".
        client.set(HEADER_MCP_PROTOCOL_VERSION, "2099-01-01");
        let mut params = alone(json!({}));
        params["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
        let reply = client.request("tools/list", params).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.error_code(), -32022);
        assert_eq!(reply.body["error"]["data"]["requested"], "2099-01-01");
        // #protocol-version-header: a method that it does not implement "MUST"
        // get "404 Not Found and a JSON-RPC error with code -32601".
        for method in ["initialize", "ping", "resources/list", "unknown/method"] {
            let reply = client.ask(method, json!({})).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method}");
            assert_eq!(reply.error_code(), -32601, "{method}");
        }
        // Nothing else is wrong with the request, so clients read the error and
        // do not take the server for an older one.
        let reply = client.ask("tools/call", json!({"name": "unknown"})).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.error_code(), -32602);
    }

    #[tokio::test]
    async fn the_core_list_is_opt_in() {
        for uri in ["/mcp?tools=core", "/mcp?tools=full"] {
            let mut client = Client::new(test_state(), uri);
            let instructions = client.initialize("2025-11-25").await["instructions"].clone();
            let list = client.request("tools/list", json!({})).await;
            let tools = list.body["result"]["tools"].as_array().unwrap().len();
            let core = uri.ends_with("core");
            assert_eq!(tools, if core { 17 } else { 47 });
            assert_eq!(instructions.as_str().unwrap().contains("tools=core"), core);
            let list = client.ask("tools/list", json!({})).await;
            assert_eq!(
                list.body["result"]["tools"].as_array().unwrap().len(),
                tools
            );
        }
    }

    /// A bridge to a page where every action works.
    async fn working_page() -> Bridge {
        let (bridge, mut commands) = crate::bridge::test_queued_bridge().await;
        let page = bridge.clone();
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                let command: Value = serde_json::from_str(&command).unwrap();
                let reply = json!({"id": command["id"], "result": {
                    "action": "click", "tag": "button", "found": true, "applied": true,
                    "windowId": "main", "snapshot": "- button", "refs": {}, "meta": {}
                }});
                crate::bridge::test_page_message(&page, reply).await;
            }
        });
        bridge
    }

    /// Debug builds, which is how the plugin runs in an app, have large frames.
    /// An overflow aborts the app, and here the tests.
    #[test]
    fn a_batch_needs_less_than_a_quarter_of_a_workers_stack() {
        let run = async || {
            let state = McpState {
                bridge: working_page().await,
                ..test_state()
            };
            let call = json!({"name": "batch_actions", "arguments": {"actions": [
                {"tool": "webview_act_and_verify", "args": {
                    "action": "click", "selector": "#save", "waitForSelector": "#saved",
                    "verifyDom": true, "verifyScreenshot": true
                }},
                {"tool": "webview_interact", "args": {"action": "click", "selector": "#save"}},
                {"tool": "debug_snapshot"},
            ]}});
            let mut client = Client::new(state.clone(), "/mcp");
            let alone = client.ask("tools/call", call.clone()).await.body;
            let mut client = Client::new(state.clone(), "/mcp");
            client.initialize("2025-03-26").await;
            let in_session = client.request("tools/call", call.clone()).await.body;
            let message =
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": call});
            let in_batch = client.post(json!([message])).await.body[0].take();
            let (mut events, client) = open_legacy(&state, "/sse").await;
            client.post(message).await;
            let legacy = next_message(&mut events).await;
            for reply in [alone, in_session, in_batch, legacy] {
                let report = reply["result"]["content"][0]["text"].as_str();
                let report = report.unwrap_or_else(|| panic!("{reply}"));
                assert!(report.contains(r#""succeeded":3"#), "{report}");
            }
        };
        let worker = std::thread::Builder::new()
            .name("a batch on a small stack".into())
            .stack_size(512 * 1024);
        let work = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            runtime.unwrap().block_on(run());
        };
        worker.spawn(work).unwrap().join().unwrap();
    }

    #[test]
    fn the_app_is_named_without_its_private_paths() {
        let meta = app_meta(&json!({"appId":"com.example","appName":"Example","pid":7,
            "pluginVersion":"0.17.5","workspacePath":"/private","projectName":"Example",
            "projectRoot":"/src/example"}));
        assert_eq!(
            meta,
            json!({"appId":"com.example","appName":"Example","pid":7,
                "pluginVersion":"0.17.5","projectName":"Example","projectRoot":"/src/example"})
        );
    }

    #[tokio::test]
    async fn get_mcp_does_not_emit_legacy_endpoint_event() {
        let reply = Client::new(test_state(), "/mcp")
            .send(Method::GET, "")
            .await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.headers[ALLOW], "POST, DELETE");
    }

    #[tokio::test]
    async fn requests_in_the_wrong_form_are_refused() {
        for (header, value, status) in [
            ("origin", "https://example.com", StatusCode::FORBIDDEN),
            ("accept", "application/json", StatusCode::NOT_ACCEPTABLE),
            (
                "content-type",
                "text/plain",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
        ] {
            let mut client = Client::new(test_state(), "/mcp");
            client.set(header, value);
            let reply = client.request("ping", json!({})).await;
            assert_eq!(reply.status, status, "{header}");
            assert_eq!(reply.error_code(), -32000, "{header}");
        }
    }

    /// #security-endpoint: "If the Origin header is present and invalid, servers
    /// MUST respond with HTTP 403 Forbidden." The older versions agree.
    #[tokio::test]
    async fn only_pages_of_this_machine_may_ask() {
        for (origin, allowed) in [
            (&b"http://localhost:1420"[..], true),
            (b"http://127.0.0.1:1420", true),
            (b"tauri://localhost", true),
            (b"https://example.com", false),
            (b"http://localhost.example.com:1420", false),
            (b"null", false),
            (b"\xff", false),
        ] {
            let mut client = Client::new(test_state(), "/mcp");
            let origin = HeaderValue::from_bytes(origin).unwrap();
            client.headers.insert("origin", origin.clone());
            let reply = client.ask("server/discover", json!({})).await;
            let forbidden = reply.status == StatusCode::FORBIDDEN;
            assert_eq!(forbidden, !allowed, "{origin:?}");
        }
    }

    /// The next event of a stream, as name and data.
    async fn next_event(events: &mut BodyDataStream) -> (String, String) {
        let event = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
        let event = event.expect("an event arrives").unwrap().unwrap();
        let event = std::str::from_utf8(&event).unwrap();
        let field = |name| {
            let mut lines = event.lines();
            lines.find_map(|line| line.strip_prefix(name)).unwrap()
        };
        (field("event: ").into(), field("data: ").into())
    }

    /// Open the event stream; returns it and a client for its endpoint.
    async fn open_legacy(state: &McpState, uri: &str) -> (BodyDataStream, Client) {
        let request = Request::get(uri).body(Body::empty()).unwrap();
        let response = router(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut events = response.into_body().into_data_stream();
        let (name, endpoint) = next_event(&mut events).await;
        assert_eq!(name, "endpoint");
        let mut client = Client::new(state.clone(), &endpoint);
        client.headers.remove(ACCEPT);
        (events, client)
    }

    async fn next_message(events: &mut BodyDataStream) -> Value {
        let (name, data) = next_event(events).await;
        assert_eq!(name, "message");
        serde_json::from_str(&data).unwrap()
    }

    #[tokio::test]
    async fn the_legacy_transport_completes_its_handshake() {
        let state = test_state();
        let (mut events, client) = open_legacy(&state, "/sse").await;
        let accepted = |reply: Reply| {
            assert_eq!(reply.status, StatusCode::ACCEPTED);
            assert_eq!(reply.body, Value::Null, "the reply is on the stream");
        };
        for version in ["2024-11-05", "2025-06-18"] {
            accepted(
                client
                    .request("initialize", json!({"protocolVersion": version}))
                    .await,
            );
            assert_eq!(
                next_message(&mut events).await,
                json!({"jsonrpc": "2.0", "id": 7, "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "tauri-connector", "version": env!("CARGO_PKG_VERSION")}
                }})
            );
        }
        // Not answered, so the next message is the reply to `ping`.
        accepted(
            client
                .post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .await,
        );
        accepted(client.request("ping", json!({})).await);
        let pong = next_message(&mut events).await;
        assert_eq!(pong, json!({"jsonrpc": "2.0", "id": 7, "result": {}}));
        accepted(
            client
                .post(json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]))
                .await,
        );
        assert_eq!(next_message(&mut events).await["error"]["code"], -32600);

        // Acknowledged before the tool can even start.
        let busy = state.app_handle.lock().await;
        accepted(client.call_tool().await);
        drop(busy);
        let reply = next_message(&mut events).await;
        assert_eq!(reply["result"]["content"][0]["type"], "text");
        assert!(reply["result"].get("structuredContent").is_none());

        let (mut events, client) = open_legacy(&state, "/sse?tools=core").await;
        accepted(client.request("tools/list", json!({})).await);
        let list = next_message(&mut events).await;
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 17);
    }

    #[tokio::test]
    async fn a_legacy_session_ends_with_its_stream() {
        let state = test_state();
        let (events, client) = open_legacy(&state, "/sse").await;
        drop(events);
        assert!(state.legacy_sessions.lock().unwrap().is_empty());
        let reply = client.request("ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        let reply = Client::new(state, "/message")
            .request("ping", json!({}))
            .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }
}
