//! Internal WebSocket bridge for reliable JS execution in the webview.
//!
//! Instead of relying on `window.__TAURI__` (which may not be available in all
//! WebKit content worlds), this bridge injects a small JS client that connects
//! back to the plugin via a dedicated internal WebSocket. Results are delivered
//! through this channel, completely bypassing Tauri's IPC layer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener as TokioTcpListener;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::protocol::{BridgeCommand, BridgeResult};

type PendingMap = Arc<StdMutex<HashMap<String, PendingRequest>>>;

/// Receives page results that arrive after their caller stopped waiting.
pub type LateSettlementHook =
    Arc<dyn Fn(&str, crate::workflow::resources::LateOutcome) + Send + Sync>;

/// Receives the label of a window whose new document became usable.
pub type PageReadyHook = Arc<dyn Fn(&str) + Send + Sync>;

/// How long a timed-out request keeps listening for its page result.
const LATE_SETTLEMENT_WINDOW: Duration = Duration::from_secs(600);

/// Largest page reply passed on to a caller. One over it fails its own
/// request as `response_too_large`; the connection and its other requests
/// carry on.
pub(crate) const MAX_REPLY_BYTES: usize = connector_client::MAX_MESSAGE_BYTES;

/// Largest message read from a page. A bigger one ends the connection, so
/// leave room for every reply the page itself lets through: it counts UTF-16
/// units, and one unit takes up to three bytes here.
const MAX_MESSAGE_BYTES: usize = 256 << 20;
const _: () = assert!(MAX_MESSAGE_BYTES > 3 * MAX_REPLY_BYTES);

/// Reads an answer that came after its caller gave up like one in time: only
/// the connector's own scripts report a failure in the value they return.
fn late_outcome(
    result: &Result<serde_json::Value, BridgeError>,
    own_script: bool,
) -> crate::workflow::resources::LateOutcome {
    use crate::workflow::resources::LateOutcome;
    let effect_free = match result {
        Ok(answer) if own_script && (answer["ok"] == false || !answer["error"].is_null()) => {
            answer["dispatched"] == false || answer["effect"] == "none"
        }
        Ok(_) => return LateOutcome::Succeeded,
        Err(BridgeError::ExecutionFailed { effect, .. }) => {
            *effect == connector_client::outcome::EffectStatus::None
        }
        Err(_) => return LateOutcome::Lost,
    };
    if effect_free {
        LateOutcome::FailedWithoutEffect
    } else {
        LateOutcome::Failed
    }
}

struct PendingRequest {
    conn_id: String,
    registration_id: uuid::Uuid,
    tx: oneshot::Sender<Result<serde_json::Value, BridgeError>>,
    /// The caller already timed out; the entry only waits for a late result
    /// so it can settle quarantine. It is not an in-flight request.
    awaiting_late_result: bool,
}

/// Transport failure classification; only `NotDispatched` permits fallback.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    #[error("not_dispatched: {reason} (requestId: {request_id})")]
    NotDispatched { request_id: String, reason: String },
    #[error("execution_failed: {error} (requestId: {request_id})")]
    ExecutionFailed {
        request_id: String,
        error: String,
        /// `None` only when the page observed no backend-capable dispatch
        /// while the script ran; a write that may have landed stays `Possible`.
        effect: connector_client::outcome::EffectStatus,
    },
    #[error("outcome_unknown: {reason} (requestId: {request_id}); remote execution may continue")]
    DispatchedOutcomeUnknown { request_id: String, reason: String },
}

impl BridgeError {
    pub fn request_id(&self) -> &str {
        match self {
            Self::NotDispatched { request_id, .. }
            | Self::ExecutionFailed { request_id, .. }
            | Self::DispatchedOutcomeUnknown { request_id, .. } => request_id,
        }
    }

    pub fn is_dispatched(&self) -> bool {
        !matches!(self, Self::NotDispatched { .. })
    }
}

/// Synchronous cleanup also runs when a suspended future is dropped. The maps
/// protected here contain only small bookkeeping operations, never awaited I/O.
struct CleanupGuard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for CleanupGuard<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

struct DispatchRequest<'a> {
    id: &'a str,
    asked: Instant,
    deadline: Instant,
    authorize: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
}

impl DispatchRequest<'_> {
    fn not_dispatched(&self, reason: impl Into<String>) -> BridgeError {
        BridgeError::NotDispatched {
            request_id: self.id.to_string(),
            reason: reason.into(),
        }
    }

    fn unknown(&self, reason: impl Into<String>) -> BridgeError {
        BridgeError::DispatchedOutcomeUnknown {
            request_id: self.id.to_string(),
            reason: reason.into(),
        }
    }

    /// The window closed while this request waited for its page.
    fn window_closed(&self, window_id: &str) -> BridgeError {
        self.not_dispatched(format!(
            "window_not_ready: window '{window_id}' was closed, so the script was not sent"
        ))
    }

    /// A probe that goes ahead of this request, and when to give up on it. Its
    /// own deadline is later: a transport that times out waits on for a late
    /// answer and reports it, as if a caller had asked.
    fn probe<'a>(&self, id: &'a str) -> (DispatchRequest<'a>, Instant) {
        let answer_by = std::cmp::min(self.deadline, Instant::now() + BACKGROUND_PROBE);
        let probe = DispatchRequest {
            id,
            asked: self.asked,
            deadline: answer_by + NOT_RUN_RETRY,
            authorize: None,
        };
        (probe, answer_by)
    }

    /// The end of this request in the page's time. Never later than here, so a
    /// script does not start once its caller was told that time is up.
    fn page_deadline(&self) -> u64 {
        // In this order: a pause between the two must not make it later.
        let now = now_ms();
        let left = self.deadline.saturating_duration_since(Instant::now());
        // A caller may name any limit, also the largest number there is.
        now.saturating_add(left.as_millis() as u64)
    }

    /// Nobody waits for the answer any more, so the script must not run later.
    fn ensure_client(&self) -> Result<(), BridgeError> {
        if crate::workflow::resources::client_gone() {
            return Err(self.not_dispatched("cancelled_before_dispatch: the client disconnected or cancelled this request while it waited for the page, so the script was not sent"));
        }
        Ok(())
    }

    fn ensure_budget(&self) -> Result<(), BridgeError> {
        if self.asked.elapsed() > HELD_UP {
            self.ensure_client()?;
        }
        if self.authorize.is_some_and(|check| !check()) {
            return Err(self.not_dispatched("Host authorization was revoked before dispatch"));
        }
        if Instant::now() >= self.deadline {
            Err(self.not_dispatched("Execution deadline expired before dispatch"))
        } else {
            Ok(())
        }
    }
}
type ClientMap = Arc<Mutex<HashMap<String, BridgeClient>>>;
type ConnectionRegistry = Arc<StdMutex<HashMap<String, ConnectionState>>>;

#[derive(Clone, Default, PartialEq, Eq)]
struct ConnectionState {
    bridge_key: String,
    conn_id: Option<String>,
    // Retain disconnect revisions so a no-WS pin cannot revive after a socket
    // appears and disappears again, even if nobody checked the pin in between.
    revision: u64,
}

impl ConnectionState {
    fn set_connection(&mut self, conn_id: Option<String>) {
        if self.conn_id != conn_id {
            self.conn_id = conn_id;
            self.revision += 1;
        }
    }
}

/// A transport identity captured once for a host-authorized operation/session.
/// It also represents the legitimate no-WS eval route. Authorization may check
/// this synchronously while dispatch holds the async clients lock.
#[derive(Clone)]
pub(crate) struct BridgeConnectionPin {
    window_id: String,
    bridge_key: String,
    connection: ConnectionState,
    tx: Option<mpsc::UnboundedSender<String>>,
    connections: ConnectionRegistry,
}

impl BridgeConnectionPin {
    pub(crate) fn is_current(&self) -> bool {
        if self.tx.as_ref().is_some_and(|tx| tx.is_closed())
            || !crate::identity::verify_bridge_key(&self.window_id, &self.bridge_key)
        {
            return false;
        }
        self.connections
            .lock()
            .unwrap()
            .get(&self.window_id)
            .cloned()
            .unwrap_or_default()
            == self.connection
    }
}

#[derive(Clone)]
pub struct BridgeClient {
    pub window_id: String,
    pub connected_at_ms: u64,
    pub bridge_key: String,
    /// Identity of the underlying WS connection. A late disconnect of a stale
    /// socket must not remove a newer client registered under the same label.
    pub conn_id: String,
    pub tx: mpsc::UnboundedSender<String>,
    /// The page reported that its CSP blocks string compilation (no
    /// 'unsafe-eval'), so commands are delivered as native eval code.
    pub eval_blocked: bool,
}

/// What the host has seen of one window, so that not every command has to ask
/// the main thread and the page again.
#[derive(Default)]
struct WindowRecord {
    /// Grows with every window, navigation, page-load and connection event.
    changes: u64,
    /// When the page last ran a command, unless something changed since.
    answered: Option<Instant>,
    /// When the window was last looked at, if it was in view then.
    in_view: Option<Instant>,
    /// The page knows when it is about to be replaced (it has the Navigation
    /// API) and then refuses commands itself; see `js/early.js`.
    reports_navigation: bool,
    /// The document became usable before it finished loading: an image or
    /// another subresource keeps the webview "loading".
    unfinished: bool,
    /// What the webview was last about to load, in the page or in a frame.
    requested: Option<(tauri::Url, Instant)>,
    /// When a script whose text starts a navigation was last sent, the page
    /// last said in a reply that it is about to go, or the webview last asked
    /// for a new document, in the page or in a frame.
    navigation_seen: Option<Instant>,
    /// Handshakes refused for their key since this document was committed,
    /// and when the last one came.
    refused_handshakes: Option<(u32, Instant)>,
}

impl WindowRecord {
    fn changed(&mut self) {
        self.changes += 1;
        self.answered = None;
    }

    /// Whether a webview that says it is loading replaces the document, given
    /// the URL it shows.
    ///
    /// A document that became usable before it finished keeps the webview
    /// loading while an image hangs. Then only a document that was requested
    /// a moment ago, and whose URL is shown by now, is a new one: frames
    /// request documents too, but their URL is never shown.
    ///
    /// A page that refuses commands itself while it leaves does not make this
    /// needless: a command that reaches it too late to be refused is lost
    /// with it, and its outcome stays unknown.
    fn is_replaced(&self, shown: Option<&tauri::Url>) -> bool {
        !self.unfinished
            || self.requested.as_ref().is_some_and(|(url, at)| {
                at.elapsed() < Duration::from_millis(NAV_REQUEST_WINDOW_MS) && Some(url) == shown
            })
    }
}

/// What the page's last answer still says about it.
struct PageProof {
    /// [`WindowRecord::changes`] at the time.
    changes: u64,
    /// The page ran a command a moment ago, in view, and nothing changed
    /// since.
    alive: bool,
    /// Alive, still in view, and a navigation requested since then would have
    /// shown.
    stays: bool,
}

/// One look at a window from the main thread.
#[derive(Clone, Copy)]
struct WindowLook {
    focused: bool,
    /// Neither hidden nor minimized; it may still be covered.
    on_screen: bool,
    /// On screen and not covered. macOS may suspend any other page or let it
    /// starve, also right after it answered.
    in_view: bool,
    /// A new document is on its way, and the current one would still answer.
    leaving: bool,
}

/// Result of installing the bridge in a window's current document.
enum Injection {
    Sent,
    /// The document's origin, which the plugin does not inject into.
    OutOfScope(String),
    /// No document to inject into yet, or the webview refused the script.
    Failed,
}

/// Runs one piece of native eval code in a window's page.
type NativeEval = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Stand-ins for what a unit test lacks: a webview, a window and a desktop.
#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    /// Receives native eval code instead of a webview.
    native_sink: StdMutex<Option<mpsc::UnboundedSender<String>>>,
    background: StdMutex<Option<bool>>,
    hidden: StdMutex<Option<bool>>,
    covered: std::sync::atomic::AtomicBool,
    leaving: std::sync::atomic::AtomicBool,
    window_missing: StdMutex<Option<bool>>,
    /// Whether the eval fallback channel answers a probe.
    eval_probe: StdMutex<Option<bool>>,
    /// The page's origin, when the plugin does not inject into it.
    out_of_scope: StdMutex<Option<String>>,
    /// How often the main thread was asked about a window.
    looks: std::sync::atomic::AtomicUsize,
}

/// Manages the internal WebSocket bridge to the webview.
#[derive(Clone)]
pub struct Bridge {
    /// Port the internal WebSocket listens on
    port: u16,
    /// Connected webview bridge clients, keyed by Tauri window label.
    clients: ClientMap,
    /// Synchronous identity mirror for authorization closures. Every mutation
    /// holds clients first, then this registry; no guard crosses awaited I/O.
    connections: ConnectionRegistry,
    /// Pending JS evaluation results, keyed by request ID
    pending: PendingMap,
    /// App handle for eval-based fallback execution
    app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
    runtime: Arc<crate::runtime::RuntimeManager>,
    /// Lifts resource quarantine when a timed-out request settles later.
    late_hook: Arc<StdMutex<Option<LateSettlementHook>>>,
    page_ready_hook: Arc<StdMutex<Option<PageReadyHook>>>,
    /// Keyed by window label. Held only for bookkeeping, never across an
    /// await or a wait for the main thread.
    windows: Arc<StdMutex<HashMap<String, WindowRecord>>>,
    #[cfg(test)]
    test: Arc<TestHooks>,
}

/// Pause between attempts while a gated script reports the page is not ready.
const NOT_RUN_RETRY: Duration = Duration::from_millis(50);

/// Asks a page whether it still answers. The bridge in the page knows this text
/// and does not compile it, because a strict CSP would report that to the app.
const LIVENESS_PROBE: &str = "/*__CONNECTOR_LIVENESS__*/1";

/// How long a page in a background window gets to answer a liveness probe
/// before a command is refused as `window_not_visible` (nothing sent).
const BACKGROUND_PROBE: Duration = Duration::from_millis(1500);

/// How long a command waits for a page with no bridge client and a silent
/// eval channel (app starting, first compile, reload) before it is refused
/// as `bridge_not_connected`, instead of spending its whole deadline.
const BRIDGE_CONNECT_WAIT: Duration = Duration::from_millis(3000);

/// A command that was held up for longer is given up if its client is gone.
/// A shorter delay is normal, and a client may send a command and disconnect
/// at once.
const HELD_UP: Duration = Duration::from_millis(1000);

/// How long an answer proves that the page is alive, and a look that its
/// window is in view. Short, because macOS reports no event when a window is
/// covered, or hidden while it has no focus.
const RECENT_ANSWER: Duration = Duration::from_millis(1000);

/// How long the main thread gets to answer a [`WindowLook`].
const WINDOW_LOOK_WAIT: Duration = Duration::from_millis(500);

const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(10);
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(1);

/// The next connection. A failed accept says nothing about later ones (a
/// process can be out of file descriptors for a moment), so log it, wait a
/// little longer each time and try again.
pub(crate) async fn accept_next<T, F>(mut accept: impl FnMut() -> F, who: &str) -> T
where
    F: Future<Output = std::io::Result<T>>,
{
    let mut delay = ACCEPT_RETRY_MIN;
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => eprintln!("{who} Accept failed, retrying in {delay:?}: {error}"),
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(ACCEPT_RETRY_MAX);
    }
}

impl Bridge {
    /// Start the internal bridge WebSocket server.
    /// Returns the Bridge handle and the port it's listening on.
    ///
    /// The listener is bound before returning, so a bind failure is reported
    /// to the caller instead of leaving a handle to a bridge nobody serves.
    /// Must be called from within a Tokio runtime.
    #[cfg(test)]
    pub fn start() -> Result<Self, String> {
        // Unit tests model an unlocked desktop unless they explicitly inject a lock.
        connector_client::screen::force_screen_locked(Some(Some(false)));
        let (plan, _) = connector_client::ports::env_port(
            connector_client::ports::BRIDGE_PORT_VAR,
            connector_client::ports::BRIDGE_RANGE_VAR,
            None,
            None,
            connector_client::ports::DEFAULT_BRIDGE_RANGE,
        )?;
        Self::start_on(&plan)
    }

    /// [`Self::start`] on a resolved port plan (default 9300-9400;
    /// `TAURI_CONNECTOR_BRIDGE_PORT` exact, `..._BRIDGE_PORT_RANGE` range).
    pub fn start_on(plan: &connector_client::ports::PortPlan) -> Result<Self, String> {
        let (std_listener, port) = crate::net::bind_plan("127.0.0.1", plan)?;
        let listener = TokioTcpListener::from_std(std_listener)
            .map_err(|e| format!("Failed to register bridge listener: {e}"))?;

        let bridge = Self::with_port(port);
        let server = bridge.clone();
        tokio::spawn(async move { server.run_server(listener).await });

        println!("[connector][bridge] Internal bridge on port {port}");
        Ok(bridge)
    }

    fn with_port(port: u16) -> Self {
        Self {
            port,
            clients: Arc::default(),
            connections: Arc::default(),
            pending: Arc::default(),
            app_handle: Arc::default(),
            runtime: Arc::default(),
            late_hook: Arc::default(),
            page_ready_hook: Arc::default(),
            windows: Arc::default(),
            #[cfg(test)]
            test: Arc::default(),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Install the receiver for results that arrive after a caller timed out.
    pub fn set_late_settlement_hook(&self, hook: LateSettlementHook) {
        *self.late_hook.lock().unwrap() = Some(hook);
    }

    /// Keep waiting for a timed-out request's page result, then report it.
    fn watch_late_settlement(
        &self,
        request_id: &str,
        script: &PageScript,
        rx: oneshot::Receiver<Result<serde_json::Value, BridgeError>>,
        cleanup: impl FnOnce() + Send + 'static,
    ) {
        let hook = self.late_hook.lock().unwrap().clone();
        if let Some(entry) = self.pending.lock().unwrap().get_mut(request_id) {
            entry.awaiting_late_result = true;
        }
        let request_id = request_id.to_string();
        let own_script = !script.from_caller;
        tokio::spawn(async move {
            let outcome = match tokio::time::timeout(LATE_SETTLEMENT_WINDOW, rx).await {
                Ok(Ok(result)) => late_outcome(&result, own_script),
                _ => crate::workflow::resources::LateOutcome::Lost,
            };
            cleanup();
            if let Some(hook) = hook {
                hook(&request_id, outcome);
            }
        });
    }

    /// Set the app handle for eval-based fallback JS execution.
    pub async fn set_app_handle(&self, handle: tauri::AppHandle) {
        *self.app_handle.lock().await = Some(handle);
    }

    /// Install the receiver for documents that become usable.
    pub fn set_page_ready_hook(&self, hook: PageReadyHook) {
        *self.page_ready_hook.lock().unwrap() = Some(hook);
    }

    fn with_record<T>(&self, window_id: &str, update: impl FnOnce(&mut WindowRecord) -> T) -> T {
        let mut windows = self.windows.lock().unwrap();
        update(windows.entry(window_id.to_string()).or_default())
    }

    /// The window was focused, moved, hidden, shown or changed in some other
    /// way: what its page last answered proves nothing any more.
    pub(crate) fn window_changed(&self, window_id: &str) {
        self.with_record(window_id, WindowRecord::changed);
    }

    /// The webview is about to go to `url`, in the page or in one of its
    /// frames, and shows `shown` until then.
    pub(crate) fn navigation_requested(
        &self,
        window_id: &str,
        url: &tauri::Url,
        shown: Option<&tauri::Url>,
    ) {
        let page = |url: &tauri::Url| {
            let mut url = url.clone();
            url.set_fragment(None);
            url
        };
        let same_page =
            url.fragment().is_some() && shown.is_some_and(|shown| page(shown) == page(url));
        self.with_record(window_id, |record| {
            record.changed();
            // Going to a fragment of the page keeps the document. If the URL
            // has that fragment already, this may as well be a reload, and
            // only a page that has the Navigation API can tell.
            let stays = same_page && (shown != Some(url) || record.reports_navigation);
            if !stays {
                record.requested = Some((url.clone(), Instant::now()));
                record.navigation_seen = Some(Instant::now());
            }
        });
    }

    /// A new document was committed. It gets its own bridge key, so nothing
    /// the previous document still sends can pass for it.
    pub(crate) fn page_started(&self, window_id: &str) {
        self.with_record(window_id, |record| {
            crate::identity::page_navigation(window_id);
            *record = WindowRecord {
                changes: record.changes + 1,
                ..Default::default()
            };
        });
    }

    /// The document holding `key` is usable: its bridge connected, or it
    /// reported a parsed DOM. Its images may still be loading.
    pub(crate) fn page_ready(&self, window_id: &str, key: &str) {
        let first = self.with_record(window_id, |record| {
            let first = crate::identity::verify_bridge_key(window_id, key)
                && crate::identity::page_loading(window_id);
            if first {
                crate::identity::page_loaded(window_id);
                record.changed();
                record.unfinished = true;
            }
            first
        });
        if first {
            self.report_page_ready(window_id);
        }
    }

    /// The document finished loading. Returns whether it had not reported
    /// itself usable before, so its bridge may be missing.
    pub(crate) fn page_finished(&self, window_id: &str) -> bool {
        self.with_record(window_id, |record| {
            let silent = crate::identity::page_loading(window_id);
            crate::identity::page_loaded(window_id);
            record.changed();
            record.unfinished = false;
            silent
        })
    }

    pub(crate) fn report_page_ready(&self, window_id: &str) {
        let hook = self.page_ready_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(window_id);
        }
    }

    /// Labels of the connected pages and of every open webview window.
    pub(crate) async fn window_labels(&self) -> Vec<String> {
        use tauri::Manager;
        let mut labels: Vec<String> = self.clients.lock().await.keys().cloned().collect();
        if let Some(app) = self.app() {
            labels.extend(app.webview_windows().into_keys());
        }
        labels.sort();
        labels.dedup();
        labels
    }

    /// The window that a command for the default `main` is for in an app that
    /// has no such window: its only connected page, or its only window while
    /// that page is not connected.
    pub(crate) async fn window_instead_of_main(
        &self,
        app: Option<&tauri::AppHandle>,
    ) -> Option<String> {
        use tauri::Manager;
        let mut pages: Vec<String> = self.clients.lock().await.keys().cloned().collect();
        let windows: Vec<String> =
            app.map_or_else(Vec::new, |app| app.webview_windows().into_keys().collect());
        #[cfg(test)]
        let windows = match *self.test.window_missing.lock().unwrap() {
            Some(false) => vec!["main".to_string()],
            _ => windows,
        };
        if pages.iter().chain(&windows).any(|label| label == "main") {
            return None;
        }
        if pages.is_empty() {
            pages = windows;
        }
        let only = pages.pop()?;
        pages.is_empty().then_some(only)
    }

    pub(crate) async fn pin_connection(&self, window_id: &str) -> BridgeConnectionPin {
        let clients = self.clients.lock().await;
        let client = clients.get(window_id);
        let bridge_key = client
            .map(|client| client.bridge_key.clone())
            .unwrap_or_else(|| crate::identity::bridge_key(window_id));
        let mut connections = self.connections.lock().unwrap();
        let connection = connections.entry(window_id.to_string()).or_default();
        if connection.bridge_key != bridge_key {
            // A recreated no-WS window starts a new transport lifetime even if
            // destruction cleanup for the old label has not acquired its lock.
            *connection = ConnectionState {
                bridge_key: bridge_key.clone(),
                conn_id: client.map(|client| client.conn_id.clone()),
                revision: 0,
            };
        }
        BridgeConnectionPin {
            window_id: window_id.to_string(),
            bridge_key,
            connection: connection.clone(),
            tx: client.map(|client| client.tx.clone()),
            connections: self.connections.clone(),
        }
    }

    /// Execute JavaScript; fallback is permitted only before dispatch.
    pub async fn execute_js_for_window_typed(
        &self,
        script: &str,
        timeout_ms: u64,
        window_id: &str,
    ) -> Result<serde_json::Value, BridgeError> {
        let id = uuid::Uuid::new_v4().to_string();
        self.execute_js_for_window_with_request_id(script, timeout_ms, window_id, &id)
            .await
    }

    /// The workflow journal supplies the logical operation ID before dispatch.
    /// Reusing an ID is not an idempotency guarantee across page/app restarts.
    pub async fn execute_js_for_window_with_request_id(
        &self,
        script: &str,
        timeout_ms: u64,
        window_id: &str,
        request_id: &str,
    ) -> Result<serde_json::Value, BridgeError> {
        self.execute_js_authorized(script, timeout_ms, window_id, request_id, None)
            .await
    }

    pub async fn execute_js_authorized(
        &self,
        script: &str,
        timeout_ms: u64,
        window_id: &str,
        request_id: &str,
        authorize: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<serde_json::Value, BridgeError> {
        self.execute_page_script(
            &PageScript::trusted(script),
            timeout_ms,
            window_id,
            request_id,
            authorize,
        )
        .await
    }

    /// Whether the window's page reported a CSP that blocks string
    /// compilation. `None` when no bridge client is connected.
    pub async fn eval_blocked(&self, window_id: &str) -> Option<bool> {
        self.clients
            .lock()
            .await
            .get(window_id)
            .map(|client| client.eval_blocked)
    }

    /// Run a script that has several page forms (see [`PageScript`]).
    pub async fn execute_page_script(
        &self,
        script: &PageScript,
        timeout_ms: u64,
        window_id: &str,
        request_id: &str,
        authorize: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<serde_json::Value, BridgeError> {
        let asked = Instant::now();
        let request = DispatchRequest {
            id: request_id,
            asked,
            deadline: asked + Duration::from_millis(timeout_ms),
            authorize,
        };
        // Lock state is native and cheap: check before any liveness probe or
        // fallback injection. Focusing cannot unlock or unthrottle WebKit.
        if let Some(note) = connector_client::screen::locked_note() {
            return Err(request.not_dispatched(note));
        }
        let starts_navigation =
            !script.ws.starts_with("/*__CONNECTOR_") && navigation_hint(&script.ws).is_some();
        // gfit 0.17.7: a command sent while the app was still starting waited
        // out its deadline. A window that does not exist yet fails at once.
        if self.window_missing(window_id).await {
            return Err(request.not_dispatched(format!(
                "window_not_ready: no webview window labelled '{window_id}' exists yet (the app may still be starting, or the label is wrong; `tauri-connector windows` lists them), so the script was not sent; retry once it opens"
            )));
        }
        let proof = self.page_proof(window_id);
        let mut leaving = false;
        if !proof.stays {
            // Right after a show/hide toggle the main thread can be too busy
            // to answer; an unknown state is probed rather than assumed
            // visible, so a page suspended by the toggle is refused, never
            // waited out.
            let look = self.look_at_window(window_id).await;
            self.with_record(window_id, |record| {
                record.in_view = look.filter(|look| look.in_view).map(|_| Instant::now());
            });
            leaving = look.is_some_and(|look| look.leaving);
            let runs = look.is_some_and(|look| look.in_view && (look.focused || proof.alive));
            // git-strata: a page in a background window can be suspended; a
            // command sent there used to wait out the whole deadline and then
            // quarantine the window. Probe first and refuse before sending.
            if !runs && !self.page_answers_probe(window_id, &request).await {
                // An unfocused window whose page is being replaced (the old
                // document stops answering) is navigating, not hidden.
                let navigating = self.navigation_recently_seen(window_id)
                    || self.leaving_document(window_id).await;
                return Err(request.not_dispatched(if navigating {
                    "page_navigating: the page did not answer a liveness probe right after a navigation started (reload, location change or form submit), so the script was not sent; retry once the new page has loaded"
                } else {
                    "window_not_visible: the page did not answer a liveness probe while its window is in the background (minimized, hidden or covered by another window), so the script was not sent. Rerun with --bring-to-front (eval, wait, screenshot) or run `tauri-connector windows focus` (MCP manage_window action=focus) first, then retry; if the window is visible, the page's main thread may be blocked"
                }));
            }
        }
        let mut navigating = self.navigation_recently_seen(window_id);
        if starts_navigation {
            self.with_record(window_id, |record| {
                record.changed();
                record.navigation_seen = Some(Instant::now());
            });
        }
        let mut reinjected = false;
        // The page's last refusal: once the deadline passes after one, report
        // it rather than a bare "deadline expired" (coarse sleeps on Windows
        // can overshoot the deadline between attempts).
        let mut refused: Option<String> = None;
        // When the page was first found with no bridge and a silent eval
        // channel; such a page gets BRIDGE_CONNECT_WAIT, not the deadline.
        let mut unconnected_since: Option<Instant> = None;
        let unready = |reason: &str| {
            let refusals = match reason {
                "bridge_not_connected" => self.refused_handshakes_note(window_id),
                _ => String::new(),
            };
            request.not_dispatched(format!(
                "{reason}: the page was {} until the deadline; the script did not run{refusals}",
                match reason {
                    "page_navigating" => "navigating away or too busy to answer",
                    "page_loading" => "still loading",
                    TOO_LATE => "too busy",
                    "bridge_not_connected" => "not connected to the connector bridge (no bridge client, and the eval fallback did not answer a probe; the dev server may still be compiling or the page reloading)",
                    _ => "missing the connector bridge",
                }
            ))
        };
        loop {
            if let Some(note) = connector_client::screen::locked_note() {
                return Err(request.not_dispatched(note));
            }
            // The page is in its way, so it only waits for a client.
            if refused.is_some() {
                request.ensure_client()?;
            }
            if let Some(reason) = refused.as_deref()
                && Instant::now() >= request.deadline
            {
                return Err(unready(reason));
            }
            if refused.is_some() {
                leaving = self.leaving_document(window_id).await;
            }
            let reason = if leaving || (navigating && !self.page_stays(window_id, &request).await) {
                // The old document is still live; do not send it anything.
                "page_navigating".to_string()
            } else {
                // Told anew each time: the clock can be set meanwhile, and the
                // deadline here stands still while the computer sleeps.
                let script = script.gated(Some(request.page_deadline()));
                let result = match self.execute_js_ws(&script, window_id, &request).await {
                    Err(BridgeError::NotDispatched { .. }) => {
                        // The same ID and absolute deadline cover both transports.
                        request.ensure_budget()?;
                        // R2 (0.17.7): with no bridge client (first compile,
                        // mid-reload) the eval fallback could swallow the
                        // script and leave an unknown outcome that
                        // quarantined backend and UI. Prove the fallback
                        // channel answers before sending the real script.
                        if self.page_proof(window_id).alive
                            || self.eval_channel_answers(window_id, &request).await
                        {
                            self.execute_js_via_eval(&script, window_id, &request).await
                        } else {
                            Err(BridgeError::ExecutionFailed {
                                request_id: request.id.to_string(),
                                error: format!("{NOT_RUN}: bridge_not_connected"),
                                effect: connector_client::outcome::EffectStatus::None,
                            })
                        }
                    }
                    result => result,
                };
                // The gate threw before the caller's script started, so
                // trying again is not a replay. Wait for the page to settle.
                match result.as_ref().err().and_then(not_run_reason) {
                    Some(reason) => reason.to_string(),
                    None => {
                        // A page that was asked to leave may answer and then go.
                        if !starts_navigation
                            && matches!(result, Ok(_) | Err(BridgeError::ExecutionFailed { .. }))
                        {
                            self.page_answered(window_id, asked, proof.changes);
                        }
                        if let (Some(reason), Err(BridgeError::NotDispatched { .. })) =
                            (refused.as_deref(), &result)
                            && Instant::now() >= request.deadline
                        {
                            return Err(unready(reason));
                        }
                        return result;
                    }
                }
            };
            if !reinjected && matches!(reason.as_str(), "helper_missing" | "bridge_not_connected") {
                // The document may have loaded before the bridge was injected.
                match self.reinject_bridge(window_id).await {
                    Injection::Sent => reinjected = true,
                    Injection::OutOfScope(origin) => {
                        return Err(request.not_dispatched(format!(
                            "origin_not_injected: window '{window_id}' shows {origin}, which is outside the plugin's injection scope (the app's own pages, its devUrl and the window URLs in its Tauri config), so the connector bridge is not installed there and the script was not sent. Waiting will not help: go back to a page of the app, or give the window that URL in the Tauri config"
                        )));
                    }
                    Injection::Failed => {}
                }
            }
            if reason == "bridge_not_connected" {
                let since = *unconnected_since.get_or_insert_with(Instant::now);
                if since.elapsed() + NOT_RUN_RETRY >= BRIDGE_CONNECT_WAIT {
                    let refusals = self.refused_handshakes_note(window_id);
                    return Err(request.not_dispatched(format!(
                        "bridge_not_connected: no webview has connected to the connector bridge for window '{window_id}' and the eval fallback did not answer within {} s (the app may still be starting, the dev server compiling or the page reloading), so the script was not sent; retry shortly{refusals}",
                        BRIDGE_CONNECT_WAIT.as_secs()
                    )));
                }
            } else {
                unconnected_since = None;
            }
            if Instant::now() + NOT_RUN_RETRY >= request.deadline {
                return Err(unready(&reason));
            }
            navigating = reason == "page_navigating";
            refused = Some(reason);
            tokio::time::sleep(NOT_RUN_RETRY).await;
        }
    }

    /// The app, unless it is not known yet or its lock is busy. Never wait
    /// for it: a holder may be spending a request's deadline, and the
    /// transports report that budget.
    fn app(&self) -> Option<tauri::AppHandle> {
        self.app_handle.try_lock().ok()?.clone()
    }

    fn webview_window(&self, window_id: &str) -> Option<tauri::WebviewWindow> {
        use tauri::Manager;
        self.app()?.get_webview_window(window_id)
    }

    /// True only when the app handle is set and has no webview window with
    /// this label. Unknown (no handle yet, lock busy) counts as present.
    async fn window_missing(&self, window_id: &str) -> bool {
        #[cfg(test)]
        if let Some(forced) = *self.test.window_missing.lock().unwrap() {
            return forced;
        }
        use tauri::Manager;
        self.app()
            .is_some_and(|app| app.get_webview_window(window_id).is_none())
    }

    fn page_proof(&self, window_id: &str) -> PageProof {
        let windows = self.windows.lock().unwrap();
        let Some(record) = windows.get(window_id) else {
            return PageProof {
                changes: 0,
                alive: false,
                stays: false,
            };
        };
        let recent = |at: Option<Instant>| at.is_some_and(|at| at.elapsed() < RECENT_ANSWER);
        let alive = record.in_view.is_some() && recent(record.answered);
        PageProof {
            changes: record.changes,
            alive,
            // Only macOS can say natively that a navigation is under way.
            stays: alive
                && recent(record.in_view)
                && (record.reports_navigation || !cfg!(target_os = "macos")),
        }
    }

    /// The page ran a command that came at `asked` and was checked against
    /// `changes`.
    fn page_answered(&self, window_id: &str, asked: Instant, changes: u64) {
        self.with_record(window_id, |record| {
            if record.changes == changes {
                record.answered = Some(Instant::now());
            }
            // Whatever was asked of the page before, it is still here.
            if record.navigation_seen.is_some_and(|at| at < asked) {
                record.navigation_seen = None;
            }
        });
    }

    /// Whether the page itself says that it is not navigating, and the host does
    /// not see a new document on its way by then. Asked with a script that does
    /// nothing: a command that is lost with a page that goes has an unknown
    /// outcome.
    async fn page_stays(&self, window_id: &str, request: &DispatchRequest<'_>) -> bool {
        let id = format!("{}:stays", request.id);
        let (probe, answer_by) = request.probe(&id);
        let script = PageScript::trusted("1").gated(None);
        let answer = self.execute_js_ws(&script, window_id, &probe);
        match tokio::time::timeout_at(answer_by, answer).await {
            Ok(Err(error @ BridgeError::ExecutionFailed { .. })) => {
                not_run_reason(&error) != Some("page_navigating")
            }
            Ok(Err(BridgeError::DispatchedOutcomeUnknown { .. })) | Err(_) => false,
            // Without a bridge the normal path decides.
            Ok(Ok(_) | Err(BridgeError::NotDispatched { .. })) => {
                !self.leaving_document(window_id).await
            }
        }
    }

    /// Ask the main thread about a window, in one visit. `None` when it does
    /// not answer in time; a window that is not known counts as in front.
    async fn look_at_window(&self, window_id: &str) -> Option<WindowLook> {
        #[cfg(test)]
        if let Some(look) = self.test.look() {
            return Some(look);
        }
        let Some(window) = self.webview_window(window_id) else {
            return Some(WindowLook {
                focused: true,
                on_screen: true,
                in_view: true,
                leaving: false,
            });
        };
        let (tx, rx) = oneshot::channel();
        let (windows, asked) = (self.windows.clone(), window.clone());
        window
            .run_on_main_thread(move || {
                let on_screen =
                    asked.is_visible().unwrap_or(true) && !asked.is_minimized().unwrap_or(false);
                let _ = tx.send(WindowLook {
                    focused: asked.is_focused().unwrap_or(true),
                    on_screen,
                    in_view: on_screen && !is_covered(&asked),
                    leaving: is_leaving(&asked, &windows),
                });
            })
            .ok()?;
        tokio::time::timeout(WINDOW_LOOK_WAIT, rx).await.ok()?.ok()
    }

    /// Whether the webview is replacing the document that would still answer.
    /// Only macOS reports that natively; elsewhere the page does.
    async fn leaving_document(&self, window_id: &str) -> bool {
        cfg!(target_os = "macos")
            && self
                .look_at_window(window_id)
                .await
                .is_some_and(|look| look.leaving)
    }

    /// Refuse a rendering-dependent read (snapshot) at once when the window
    /// is natively hidden or minimized. The page of a just-hidden window can
    /// still answer a probe for a moment and then be suspended mid-read, so
    /// probing alone gave a different answer from run to run (R2 0.17.7).
    pub(crate) async fn refuse_if_hidden(
        &self,
        window_id: &str,
        request_id: &str,
    ) -> Result<(), BridgeError> {
        if let Some(note) = connector_client::screen::locked_note() {
            return Err(BridgeError::NotDispatched {
                request_id: request_id.to_string(),
                reason: note.into(),
            });
        }
        // Always asked: a page that is about to be suspended may have answered
        // a moment ago. Unknown counts as visible.
        if self
            .look_at_window(window_id)
            .await
            .is_some_and(|look| !look.on_screen)
        {
            return Err(BridgeError::NotDispatched {
                request_id: request_id.to_string(),
                reason: format!(
                    "window_not_visible: window '{window_id}' is hidden or minimized, so its page is not rendered and the read was not sent. Run `tauri-connector windows focus` (MCP manage_window action=focus) first, then retry"
                ),
            });
        }
        Ok(())
    }

    /// A trivial command on its own request id. `false` only when the page
    /// is connected but did not answer in time; a missing client or any reply
    /// counts as answering, so the normal path (and its own errors) takes over.
    async fn page_answers_probe(&self, window_id: &str, request: &DispatchRequest<'_>) -> bool {
        let deadline = std::cmp::min(request.deadline, Instant::now() + BACKGROUND_PROBE);
        let client = {
            let Ok(clients) = tokio::time::timeout_at(deadline, self.clients.lock()).await else {
                return true;
            };
            match clients.get(window_id) {
                Some(client) => client.clone(),
                None => return true,
            }
        };
        let id = format!("{}:liveness", request.id);
        let (tx, rx) = oneshot::channel();
        let registration_id = uuid::Uuid::new_v4();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.contains_key(&id) {
                return true;
            }
            pending.insert(
                id.clone(),
                PendingRequest {
                    conn_id: client.conn_id.clone(),
                    registration_id,
                    tx,
                    awaiting_late_result: false,
                },
            );
        }
        let msg = serde_json::to_string(&BridgeCommand {
            id: id.clone(),
            script: LIVENESS_PROBE.into(),
        })
        .expect("probe serializes");
        let answered = if client.tx.send(msg).is_err() {
            true
        } else {
            tokio::time::timeout_at(deadline, rx).await.is_ok()
        };
        let mut pending = self.pending.lock().unwrap();
        if pending
            .get(&id)
            .is_some_and(|entry| entry.registration_id == registration_id)
        {
            pending.remove(&id);
        }
        answered
    }

    /// Whether there was a sign within [`NAV_REQUEST_WINDOW_MS`] that this
    /// window's page is about to go.
    fn navigation_recently_seen(&self, window_id: &str) -> bool {
        self.windows
            .lock()
            .unwrap()
            .get(window_id)
            .and_then(|record| record.navigation_seen)
            .is_some_and(|at| at.elapsed() < Duration::from_millis(NAV_REQUEST_WINDOW_MS))
    }

    /// Explains a missing connection when pages did try to connect.
    fn refused_handshakes_note(&self, window_id: &str) -> String {
        let windows = self.windows.lock().unwrap();
        let Some((count, last)) = windows
            .get(window_id)
            .and_then(|record| record.refused_handshakes)
        else {
            return String::new();
        };
        format!(
            ". Bridge handshakes refused for this window: {count}, the last one {} s ago. Their key belongs to another document or to another app whose page still uses this bridge port ({}); if that is another app, give each one its own TAURI_CONNECTOR_BRIDGE_PORT",
            last.elapsed().as_secs(),
            self.port
        )
    }

    /// Whether the eval fallback channel answers a side-effect-free probe.
    /// With no app handle the fallback refuses before dispatch on its own,
    /// so that case counts as answering.
    async fn eval_channel_answers(&self, window_id: &str, request: &DispatchRequest<'_>) -> bool {
        #[cfg(test)]
        if let Some(forced) = *self.test.eval_probe.lock().unwrap() {
            return forced;
        }
        if self.app().is_none() {
            return true;
        }
        let id = format!("{}:eval-liveness", request.id);
        let (probe, answer_by) = request.probe(&id);
        let script = PageScript::trusted(LIVENESS_PROBE);
        let answer = self.execute_js_via_eval(&script, window_id, &probe);
        match tokio::time::timeout_at(answer_by, answer).await {
            Ok(Ok(_) | Err(BridgeError::ExecutionFailed { .. })) => true,
            // Refused before injection (no window, no handle): let the real
            // attempt report its own refusal.
            Ok(Err(BridgeError::NotDispatched { .. })) => true,
            Ok(Err(BridgeError::DispatchedOutcomeUnknown { .. })) | Err(_) => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn force_eval_probe(&self, answers: Option<bool>) {
        *self.test.eval_probe.lock().unwrap() = answers;
    }

    /// `Some(false)` also says that the app has a window `main`, connected or
    /// not.
    #[cfg(test)]
    pub(crate) fn force_window_missing(&self, missing: Option<bool>) {
        *self.test.window_missing.lock().unwrap() = missing;
    }

    #[cfg(test)]
    pub(crate) fn force_hidden(&self, hidden: Option<bool>) {
        *self.test.hidden.lock().unwrap() = hidden;
    }

    #[cfg(test)]
    pub(crate) fn force_background(&self, background: Option<bool>) {
        *self.test.background.lock().unwrap() = background;
    }

    /// Inject the bridge into the current document when its origin is
    /// allowed; the init script's guard makes this idempotent. Used when the
    /// injection on page load did not take.
    async fn reinject_bridge(&self, window_id: &str) -> Injection {
        #[cfg(test)]
        if let Some(origin) = self.test.out_of_scope.lock().unwrap().clone() {
            return Injection::OutOfScope(origin);
        }
        use tauri::Manager;
        let Some(window) = self.webview_window(window_id) else {
            return Injection::Failed;
        };
        // An unanswered question or a blank first document says nothing about
        // where the page will be.
        let url = match crate::webview_url::current_async(&window, WINDOW_LOOK_WAIT).await {
            Ok(url) if url.scheme() != "about" => url,
            _ => return Injection::Failed,
        };
        if !crate::identity::origin_allowed(window.app_handle(), &url) {
            return Injection::OutOfScope(url.origin().ascii_serialization());
        }
        match window.eval(bridge_init_script(self.port, window_id)) {
            Ok(()) => Injection::Sent,
            Err(_) => Injection::Failed,
        }
    }

    /// How native eval code reaches a window's page.
    async fn native_eval(
        &self,
        window_id: &str,
        request: &DispatchRequest<'_>,
    ) -> Result<NativeEval, BridgeError> {
        #[cfg(test)]
        if let Some(sink) = self.test.native_sink.lock().unwrap().clone() {
            return Ok(Box::new(move |js| {
                sink.send(js.to_string()).map_err(|error| error.to_string())
            }));
        }
        use tauri::Manager;
        let app = tokio::time::timeout_at(request.deadline, self.app_handle.lock())
            .await
            .map_err(|_| request.not_dispatched("Deadline expired while selecting webview"))?
            .clone()
            .ok_or_else(|| request.not_dispatched("App handle not set for native delivery"))?;
        let window = app
            .get_webview_window(window_id)
            .ok_or_else(|| request.window_closed(window_id))?;
        Ok(Box::new(move |js| {
            window.eval(js).map_err(|error| error.to_string())
        }))
    }

    async fn execute_js_ws(
        &self,
        script: &PageScript,
        window_id: &str,
        request: &DispatchRequest<'_>,
    ) -> Result<serde_json::Value, BridgeError> {
        request.ensure_budget()?;
        let clients = tokio::time::timeout_at(request.deadline, self.clients.lock())
            .await
            .map_err(|_| {
                request.not_dispatched("Deadline expired while selecting bridge client")
            })?;
        let client = clients.get(window_id).cloned().ok_or_else(|| {
            request.not_dispatched(format!(
                "Bridge client for window '{window_id}' is not connected"
            ))
        })?;
        if !crate::identity::verify_bridge_key(window_id, &client.bridge_key) {
            return Err(request.not_dispatched("Bridge belongs to a previous document or window"));
        }
        // Keep the registry lock through enqueue: disconnect cleanup cannot miss
        // a request inserted for a connection that it has already removed.
        let cmd = BridgeCommand {
            id: request.id.to_string(),
            script: script.ws.clone(),
        };
        let msg = serde_json::to_string(&cmd)
            .map_err(|error| request.not_dispatched(error.to_string()))?;
        // A strict CSP blocks the page from compiling the command string, so
        // it is delivered as native eval code; the reply still uses this socket.
        let native = if client.eval_blocked {
            Some(self.native_eval(window_id, request).await?)
        } else {
            None
        };
        request.ensure_budget()?;
        let (tx, mut rx) = oneshot::channel();
        let registration_id = uuid::Uuid::new_v4();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.contains_key(request.id) {
                return Err(request.unknown("A request with this ID is already pending"));
            }
            pending.insert(
                request.id.to_string(),
                PendingRequest {
                    conn_id: client.conn_id,
                    registration_id,
                    tx,
                    awaiting_late_result: false,
                },
            );
        }
        let mut waiter = CleanupGuard(Some(|| {
            let mut pending = self.pending.lock().unwrap();
            if pending
                .get(request.id)
                .is_some_and(|entry| entry.registration_id == registration_id)
            {
                pending.remove(request.id);
            }
        }));
        // A rejected enqueue proves this command never entered the transport.
        request.ensure_budget()?;
        if let Some(eval) = native {
            let scripts = native_scripts(script, request.id, &NativeReply::Bridge);
            let transmitted_bytes = scripts.iter().map(String::len).sum();
            for js in &scripts {
                // The webview may already hold part of the sequence; never replay.
                eval(js).map_err(|e| request.unknown(format!("eval inject failed: {e}")))?;
            }
            self.runtime
                .record_transmission(&script.ws, transmitted_bytes);
        } else {
            let transmitted_bytes = msg.len();
            client
                .tx
                .send(msg)
                .map_err(|_| request.not_dispatched("Bridge client channel closed"))?;
            self.runtime
                .record_transmission(&script.ws, transmitted_bytes);
        }
        drop(clients);
        // Once queued, even a socket send failure cannot safely trigger replay.
        match tokio::time::timeout_at(request.deadline, &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(request.unknown("Bridge response channel closed")),
            Err(_) => {
                // The page may still finish; keep the pending entry so its
                // result can settle the request (and lift quarantine) later.
                waiter.0.take();
                let pending = self.pending.clone();
                let id = request.id.to_string();
                self.watch_late_settlement(request.id, script, rx, move || {
                    let mut pending = pending.lock().unwrap();
                    if pending
                        .get(&id)
                        .is_some_and(|entry| entry.registration_id == registration_id)
                    {
                        pending.remove(&id);
                    }
                });
                Err(request.unknown("WS bridge timeout"))
            }
        }
    }

    async fn execute_js_via_eval(
        &self,
        script: &PageScript,
        window_id: &str,
        request: &DispatchRequest<'_>,
    ) -> Result<serde_json::Value, BridgeError> {
        use tauri::{Listener, Manager};

        request.ensure_budget()?;
        let app = tokio::time::timeout_at(request.deadline, self.app_handle.lock())
            .await
            .map_err(|_| request.not_dispatched("Deadline expired while preparing eval fallback"))?
            .clone()
            .ok_or_else(|| request.not_dispatched("App handle not set for eval fallback"))?;
        let window = app
            .get_webview_window(window_id)
            .ok_or_else(|| request.window_closed(window_id))?;
        let id = request.id.to_string();
        // Keep the event name valid even when a caller uses a non-UUID ID.
        let event_name = format!("connector-eval-{}", uuid::Uuid::new_v4());
        let (tx, mut rx) = oneshot::channel::<Result<serde_json::Value, BridgeError>>();
        let tx = StdMutex::new(Some(tx));
        let expected_id = id.clone();
        let listener_id = app.listen(&event_name, move |event| {
            if let Some(reply) = event_reply(event.payload(), &expected_id)
                && let Some(tx) = tx.lock().unwrap().take()
            {
                let _ = tx.send(page_result(reply));
            }
        });
        let mut listener = CleanupGuard(Some(|| app.unlisten(listener_id)));
        let scripts = native_scripts(script, &id, &NativeReply::Event(&event_name));
        self.enqueue_eval(request, || {
            self.runtime
                .record_transmission(&script.ws, scripts.iter().map(String::len).sum());
            for js in &scripts {
                window.eval(js).map_err(|error| error.to_string())?;
            }
            Ok(())
        })
        .await?;
        match tokio::time::timeout_at(request.deadline, &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(request.unknown("Eval result channel closed")),
            Err(_) => {
                listener.0.take();
                let app = app.clone();
                self.watch_late_settlement(request.id, script, rx, move || {
                    app.unlisten(listener_id)
                });
                Err(request.unknown("Script execution timeout (eval path)"))
            }
        }
    }

    async fn enqueue_eval(
        &self,
        request: &DispatchRequest<'_>,
        inject: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), BridgeError> {
        let clients = tokio::time::timeout_at(request.deadline, self.clients.lock())
            .await
            .map_err(|_| request.not_dispatched("Deadline expired before eval dispatch"))?;
        // Serialize final authorization and synchronous injection with hello /
        // disconnect, just as WS enqueue does. Never hold this while waiting.
        request.ensure_budget()?;
        // The platform eval API may fail after handing work to the webview.
        // Conservatively retain uncertainty; never replay after this boundary.
        let result =
            inject().map_err(|error| request.unknown(format!("eval inject failed: {error}")));
        drop(clients);
        result
    }

    async fn runtime_target(
        &self,
        window_id: &str,
    ) -> Result<crate::runtime::RuntimeTarget, BridgeError> {
        use tauri::Manager;
        let failure = |reason: &str| BridgeError::NotDispatched {
            request_id: "runtime_target".into(),
            reason: reason.into(),
        };
        let app = self
            .app_handle
            .lock()
            .await
            .clone()
            .ok_or_else(|| failure("window_not_ready: Host identity is unavailable"))?;
        let window = app
            .get_webview_window(window_id)
            .ok_or_else(|| failure("window_not_ready: Target window is unavailable"))?;
        if crate::identity::page_loading(window_id) {
            return Err(failure("page_navigating: Target document is navigating"));
        }
        let url = crate::webview_url::current_async(&window, Duration::from_secs(2))
            .await
            .map_err(|reason| failure(&reason))?;
        if !crate::identity::origin_allowed(&app, &url) {
            return Err(failure(
                "origin_not_injected: Current origin is outside host configuration",
            ));
        }
        Ok(crate::runtime::RuntimeTarget {
            app_id: app.config().identifier.clone(),
            window_id: window_id.into(),
            window_instance_id: crate::identity::window_instance_id(window_id),
            origin: url.origin().ascii_serialization(),
            url: url.to_string(),
        })
    }

    pub async fn execute_runtime(
        &self,
        window_id: &str,
        module: &str,
        args: serde_json::Value,
        timeout_ms: u64,
        request_id: &str,
    ) -> Result<serde_json::Value, BridgeError> {
        self.execute_runtime_authorized(window_id, module, args, timeout_ms, request_id, &|| true)
            .await
    }

    pub async fn execute_runtime_authorized(
        &self,
        window_id: &str,
        module: &str,
        args: serde_json::Value,
        timeout_ms: u64,
        request_id: &str,
        authorize: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<serde_json::Value, BridgeError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let target = tokio::time::timeout_at(deadline, self.runtime_target(window_id))
            .await
            .map_err(|_| BridgeError::NotDispatched {
                request_id: request_id.into(),
                reason: "Host target lookup deadline expired".into(),
            })??;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        self.runtime
            .execute_authorized(
                self,
                &target,
                module,
                args,
                remaining,
                request_id,
                Some(authorize),
            )
            .await
    }

    pub async fn runtime_context(
        &self,
        window_id: &str,
        timeout_ms: u64,
    ) -> Result<crate::identity::ExecutionContext, BridgeError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let target = tokio::time::timeout_at(deadline, self.runtime_target(window_id))
            .await
            .map_err(|_| BridgeError::NotDispatched {
                request_id: request_id.clone(),
                reason: "Host target lookup deadline expired".into(),
            })??;
        self.runtime
            .ensure(self, &target, deadline, &request_id)
            .await
    }

    pub async fn probe_bridge(
        &self,
        window_id: &str,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, BridgeError> {
        self.probe_page(window_id,timeout_ms,"/*__CONNECTOR_RUNTIME_COMMAND__*/({responsive:window.top===window&&window.__CONNECTOR_BRIDGE__===true})").await
    }

    /// Does not install, repair, reload, or replay any business operation.
    pub async fn probe_runtime(
        &self,
        window_id: &str,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, BridgeError> {
        self.probe_page(window_id, timeout_ms, crate::runtime::PROBE)
            .await
    }

    async fn probe_page(
        &self,
        window_id: &str,
        timeout_ms: u64,
        script: &str,
    ) -> Result<serde_json::Value, BridgeError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        tokio::time::timeout_at(deadline, self.runtime_target(window_id))
            .await
            .map_err(|_| BridgeError::NotDispatched {
                request_id: request_id.clone(),
                reason: "Host probe lookup deadline expired".into(),
            })??;
        self.execute_js_for_window_with_request_id(
            script,
            crate::runtime::remaining(deadline, &request_id)?,
            window_id,
            &request_id,
        )
        .await
    }

    pub async fn bridge_connected(&self, window_id: &str) -> bool {
        self.clients
            .lock()
            .await
            .get(window_id)
            .is_some_and(|client| {
                !client.tx.is_closed()
                    && crate::identity::verify_bridge_key(window_id, &client.bridge_key)
            })
    }

    pub fn window_destroyed(&self, window_id: &str) {
        self.runtime.window_destroyed(window_id);
        self.windows.lock().unwrap().remove(window_id);
        // lib.rs removes the host identity before this callback. Cleanup may
        // wait for dispatch, so check the stored key again before removing a
        // label that could already belong to a recreated window.
        let bridge = self.clone();
        let window_id = window_id.to_string();
        tauri::async_runtime::spawn(async move {
            bridge.remove_destroyed_window(&window_id).await;
        });
    }

    async fn remove_destroyed_window(&self, window_id: &str) {
        let mut clients = self.clients.lock().await;
        let mut connections = self.connections.lock().unwrap();
        if connections.get(window_id).is_some_and(|connection| {
            !crate::identity::verify_bridge_key(window_id, &connection.bridge_key)
        }) {
            clients.remove(window_id);
            connections.remove(window_id);
        }
    }

    pub fn runtime_diagnostics(&self) -> serde_json::Value {
        self.runtime.diagnostics()
    }

    pub async fn status(&self) -> serde_json::Value {
        let clients = self.clients.lock().await;
        let now = now_ms();
        let list: Vec<serde_json::Value> = clients
            .values()
            .filter(|client| {
                crate::identity::verify_bridge_key(&client.window_id, &client.bridge_key)
            })
            .map(|client| {
                serde_json::json!({
                    "windowId": client.window_id,
                    "connected": true,
                    "evalBlocked": client.eval_blocked,
                    "ageMs": now.saturating_sub(client.connected_at_ms),
                })
            })
            .collect();
        let (awaiting_late_result, pending) = {
            let entries = self.pending.lock().unwrap();
            let late = entries.values().filter(|e| e.awaiting_late_result).count();
            (late, entries.len() - late)
        };
        let refused: Vec<serde_json::Value> = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(label, record)| {
                let (count, last) = record.refused_handshakes?;
                Some(serde_json::json!({
                    "windowId": label,
                    "count": count,
                    "lastAgoMs": last.elapsed().as_millis() as u64,
                }))
            })
            .collect();
        serde_json::json!({
            "bridge_port": self.port,
            "pluginVersion": env!("CARGO_PKG_VERSION"),
            "workflowProtocolVersion": 1,
            "inspectionProtocolVersion": 1,
            "inspection": crate::capabilities::inspection(),
            "clients": list,
            "pending": pending,
            "awaitingLateResult": awaiting_late_result,
            "refusedHandshakes": refused,
            "fallbackAvailable": self.app_handle.lock().await.is_some(),
            "screenLocked": connector_client::screen::screen_locked(),
        })
    }

    async fn run_server(&self, listener: TokioTcpListener) {
        loop {
            let (stream, addr) = accept_next(|| listener.accept(), "[connector][bridge]").await;
            if crate::server::connection_logs_enabled() {
                println!("[connector][bridge] Webview client connected from {addr}");
            }
            let bridge = self.clone();
            tokio::spawn(async move {
                if let Err(e) = bridge.serve_client(stream).await {
                    eprintln!("[connector][bridge] Client error: {e}");
                }
            });
        }
    }

    async fn serve_client(&self, stream: tokio::net::TcpStream) -> Result<(), String> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let ws_stream = tokio_tungstenite::accept_async_with_config(stream, Some(config))
            .await
            .map_err(|e| e.to_string())?;
        let (mut ws_write, mut ws_read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let mut window_id: Option<String> = None;
        let conn_id = uuid::Uuid::new_v4().to_string();
        let _connection = CleanupGuard(Some(|| {
            reject_connection_pending(&self.pending, &conn_id);
        }));

        loop {
            tokio::select! {
                outbound = rx.recv() => {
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
                            if let Some(new_window_id) =
                                self.handle_message(&text, &tx, &conn_id).await
                            {
                                window_id = Some(new_window_id);
                            }
                        }
                        Some(Ok(Message::Close(_))) => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    }
                }
            }
        }

        if let Some(window_id) = window_id {
            if self.disconnect_client(&window_id, &conn_id).await {
                println!("[connector][bridge] Webview client disconnected: {window_id}");
            } else {
                println!(
                    "[connector][bridge] Stale connection closed for {window_id}; keeping newer client"
                );
            }
        } else {
            println!("[connector][bridge] Webview client disconnected before hello");
        }

        Ok(())
    }

    async fn disconnect_client(&self, window_id: &str, conn_id: &str) -> bool {
        let mut clients = self.clients.lock().await;
        if !clients
            .get(window_id)
            .is_some_and(|client| client.conn_id == conn_id)
        {
            return false;
        }
        let mut connections = self.connections.lock().unwrap();
        clients.remove(window_id);
        connections
            .entry(window_id.to_string())
            .or_default()
            .set_connection(None);
        // A socket outlives its window by a moment; do not bring back the
        // record of a destroyed one.
        if let Some(record) = self.windows.lock().unwrap().get_mut(window_id) {
            record.changed();
        }
        true
    }

    async fn handle_message(
        &self,
        text: &str,
        tx: &mpsc::UnboundedSender<String>,
        conn_id: &str,
    ) -> Option<String> {
        if text.len() > MAX_REPLY_BYTES {
            let error = format!(
                "response_too_large: the page's reply is {} MiB, over the limit of {} MiB. The script ran, but its result was dropped; return less data",
                text.len() >> 20,
                MAX_REPLY_BYTES >> 20
            );
            self.settle(refused_reply(text, error), conn_id);
            return None;
        }
        let value: serde_json::Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(e) => {
                self.settle(unreadable_reply(text, &e), conn_id);
                return None;
            }
        };

        if value.get("type").and_then(|v| v.as_str()) == Some("hello")
            || value.get("id").and_then(|v| v.as_str()) == Some("__bridge_hello__")
        {
            return self.register_client(&value, tx, conn_id).await;
        }

        if value["navigating"] == true {
            self.page_navigates(conn_id).await;
        }
        let reply = serde_json::from_value(value).unwrap_or_else(|e| unreadable_reply(text, &e));
        self.settle(reply, conn_id);
        None
    }

    /// Bind a connection to the window whose current document sent `hello`.
    async fn register_client(
        &self,
        hello: &serde_json::Value,
        tx: &mpsc::UnboundedSender<String>,
        conn_id: &str,
    ) -> Option<String> {
        let window_id = hello
            .get("windowId")
            .and_then(|v| v.as_str())
            .unwrap_or("main")
            .to_string();
        let bridge_key = hello
            .get("bridgeKey")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !crate::identity::verify_bridge_key(&window_id, &bridge_key) {
            eprintln!(
                "[connector][bridge] Refused a handshake for window '{window_id}': its key belongs to another document or app"
            );
            self.with_record(&window_id, |record| {
                let (count, _) = record.refused_handshakes.unwrap_or((0, Instant::now()));
                record.refused_handshakes = Some((count + 1, Instant::now()));
            });
            return None;
        }
        let eval_blocked = hello["evalBlocked"] == true;
        {
            let mut clients = self.clients.lock().await;
            // Destruction/navigation may happen while hello waits for dispatch.
            if !crate::identity::verify_bridge_key(&window_id, &bridge_key) {
                return None;
            }
            let mut connections = self.connections.lock().unwrap();
            let connection = connections.entry(window_id.clone()).or_default();
            connection.bridge_key = bridge_key.clone();
            connection.set_connection(Some(conn_id.to_string()));
            clients.insert(
                window_id.clone(),
                BridgeClient {
                    window_id: window_id.clone(),
                    connected_at_ms: now_ms(),
                    bridge_key: bridge_key.clone(),
                    conn_id: conn_id.to_string(),
                    tx: tx.clone(),
                    eval_blocked,
                },
            );
        }
        self.with_record(&window_id, |record| {
            record.changed();
            record.reports_navigation = hello["navigationEvents"] == true;
            record.refused_handshakes = None;
        });
        println!(
            "[connector][bridge] Registered window bridge: {window_id}{}",
            if eval_blocked {
                " (CSP blocks eval; using native delivery)"
            } else {
                ""
            }
        );
        self.page_ready(&window_id, &bridge_key);
        Some(window_id)
    }

    /// The page on this connection says that it is about to go: a script
    /// clicked a link, or reloaded in a way its text does not show.
    async fn page_navigates(&self, conn_id: &str) {
        let clients = self.clients.lock().await;
        if let Some(client) = clients.values().find(|client| client.conn_id == conn_id) {
            self.with_record(&client.window_id, |record| {
                record.navigation_seen = Some(Instant::now());
            });
        }
    }

    /// Hand a page's reply to the caller that waits for it.
    fn settle(&self, reply: BridgeResult, conn_id: &str) {
        let mut pending = self.pending.lock().unwrap();
        // A stale socket must never resolve a newer connection's request.
        if pending
            .get(&reply.id)
            .is_some_and(|request| request.conn_id == conn_id)
        {
            let request = pending
                .remove(&reply.id)
                .expect("request checked under same lock");
            let _ = request.tx.send(page_result(reply));
        }
    }
}

fn page_result(reply: BridgeResult) -> Result<serde_json::Value, BridgeError> {
    let effect = reply.reported_effect();
    match reply.error {
        Some(error) => Err(BridgeError::ExecutionFailed {
            request_id: reply.id,
            error,
            effect,
        }),
        None => Ok(reply.result.unwrap_or(serde_json::Value::Null)),
    }
}

/// The reply that a native runner sent as an event, unless it is for another
/// request.
fn event_reply(payload: &str, request_id: &str) -> Option<BridgeResult> {
    let text = serde_json::from_str::<String>(payload).unwrap_or_else(|_| payload.to_string());
    let reply = serde_json::from_str(&text).unwrap_or_else(|e| BridgeResult {
        id: request_id.to_string(),
        ..unreadable_reply(&text, &e)
    });
    (reply.id == request_id).then_some(reply)
}

/// Turns a reply that is not passed on into the failure of its request: the
/// page is done with the script, so its caller must not wait any longer. Only
/// what is needed gets read. The rest may be too large, or be no valid JSON
/// here, like half an emoji; what is skipped is not checked.
fn refused_reply(text: &str, error: String) -> BridgeResult {
    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct Head {
        id: String,
        effect: serde_json::Value,
    }
    eprintln!("[connector][bridge] Refused a page's reply: {error}");
    let head: Head = serde_json::from_str(text).unwrap_or_default();
    BridgeResult {
        id: head.id,
        result: None,
        error: Some(error),
        effect: head.effect.as_str().map(str::to_owned),
    }
}

fn unreadable_reply(text: &str, reason: &serde_json::Error) -> BridgeResult {
    refused_reply(
        text,
        format!("The script ran, but the page's reply could not be read: {reason}"),
    )
}

/// Whether nothing of this window can be seen, because of other windows,
/// another space or a sleeping display. WebKit then treats its page as hidden.
/// Call it on the main thread.
#[cfg(target_os = "macos")]
fn is_covered(window: &tauri::WebviewWindow) -> bool {
    use objc2::{msg_send, runtime::AnyObject};
    const VISIBLE: usize = 1 << 1; // NSWindowOcclusionStateVisible
    let Ok(ns_window) = window.ns_window() else {
        return false;
    };
    if ns_window.is_null() {
        return false;
    }
    // SAFETY: Tauri hands out the live NSWindow, and this is the main thread.
    let state: usize = unsafe { msg_send![ns_window.cast::<AnyObject>(), occlusionState] };
    state & VISIBLE == 0
}

/// No other platform suspends the page of a covered window.
#[cfg(not(target_os = "macos"))]
fn is_covered(_window: &tauri::WebviewWindow) -> bool {
    false
}

/// Whether the main thread sees a new document on its way in this window.
/// Call it there.
fn is_leaving(
    window: &tauri::WebviewWindow,
    windows: &StdMutex<HashMap<String, WindowRecord>>,
) -> bool {
    // `isLoading`, and the current document is not being parsed.
    if !crate::webview_url::provisional_navigation(window) {
        return false;
    }
    let shown = crate::webview_url::current(window).ok();
    windows
        .lock()
        .unwrap()
        .get(window.label())
        .is_none_or(|record| record.is_replaced(shown.as_ref()))
}

#[cfg(test)]
impl TestHooks {
    /// The answer of a forced window state, else `None`.
    fn look(&self) -> Option<WindowLook> {
        use std::sync::atomic::Ordering;
        self.looks.fetch_add(1, Ordering::SeqCst);
        let background = *self.background.lock().unwrap();
        let hidden = *self.hidden.lock().unwrap();
        (background.is_some() || hidden.is_some()).then(|| WindowLook {
            focused: background != Some(true),
            on_screen: hidden != Some(true),
            in_view: hidden != Some(true) && !self.covered.load(Ordering::SeqCst),
            leaving: self.leaving.load(Ordering::SeqCst),
        })
    }
}

fn reject_connection_pending(pending: &PendingMap, conn_id: &str) {
    let mut requests = pending.lock().unwrap();
    let ids: Vec<_> = requests
        .iter()
        .filter(|(_, request)| request.conn_id == conn_id)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        if let Some(request) = requests.remove(&id) {
            let _ = request.tx.send(Err(BridgeError::DispatchedOutcomeUnknown {
                request_id: id,
                reason: "Bridge connection closed".into(),
            }));
        }
    }
}

/// One script in the forms the page can run it in.
///
/// Over the WebSocket the page compiles `ws` with `AsyncFunction`, which a
/// Content Security Policy without `'unsafe-eval'` blocks. Native delivery
/// (`webview.eval`, not subject to CSP) instead inlines each candidate as
/// code, one eval per candidate in order; the first that parses runs, and a
/// final step reports a syntax error with no effect when none parsed.
#[derive(Clone, Debug)]
pub struct PageScript {
    ws: String,
    candidates: Vec<InlineCandidate>,
    /// Runs a caller's code, whose value may be anything.
    from_caller: bool,
}

#[derive(Clone, Debug)]
struct InlineCandidate {
    /// An expression; inlined as `async function(){ return (<expression>); }`.
    expression: String,
    /// Only usable when the page may compile strings (it calls eval itself).
    needs_eval: bool,
}

impl PageScript {
    /// A connector-built expression; the same source works in every form.
    pub fn trusted(script: &str) -> Self {
        Self {
            ws: script.to_string(),
            candidates: vec![InlineCandidate {
                expression: script.to_string(),
                needs_eval: false,
            }],
            from_caller: false,
        }
    }

    /// The same script behind [`page_gate`]; every form refuses to start
    /// in a document that is navigating, still parsing, or missing a helper,
    /// and from `deadline` on, in the page's time.
    /// Runtime protocol scripts (marked `/*__CONNECTOR_...*/`) are exempt:
    /// they carry their own page-epoch checks, and probes must answer while
    /// a page loads.
    pub fn gated(&self, deadline: Option<u64>) -> Self {
        if self.ws.starts_with("/*__CONNECTOR_") {
            return self.clone();
        }
        let needs_bridge = BRIDGE_HELPERS.iter().any(|helper| self.ws.contains(helper));
        let gate = page_gate(needs_bridge, deadline);
        let mark = navigation_hint(&self.ws).map_or_else(String::new, mark_navigation);
        let wrap = |expression: &str| format!("({gate},{mark}(\n{expression}\n))");
        Self {
            ws: wrap(&self.ws),
            candidates: self
                .candidates
                .iter()
                .map(|candidate| InlineCandidate {
                    expression: wrap(&candidate.expression),
                    needs_eval: candidate.needs_eval,
                })
                .collect(),
            from_caller: self.from_caller,
        }
    }

    /// `ws` compiles strings in the page; it is also the first native
    /// candidate when eval is allowed. `inline` are CSP-safe fallbacks.
    pub fn with_inline(ws: String, inline: Vec<String>) -> Self {
        let mut candidates = vec![InlineCandidate {
            expression: ws.clone(),
            needs_eval: true,
        }];
        candidates.extend(inline.into_iter().map(|expression| InlineCandidate {
            expression,
            needs_eval: false,
        }));
        Self {
            ws,
            candidates,
            from_caller: true,
        }
    }
}

/// Where a natively delivered script sends its result.
enum NativeReply<'a> {
    /// The page bridge's `__CONNECTOR_RUN__`, replying on its WebSocket.
    Bridge,
    /// A self-contained runner replying through a Tauri event.
    Event(&'a str),
}

/// Native delivery scripts for tests; `event` selects the event runner.
#[cfg(test)]
pub(crate) fn test_native_scripts(
    script: &PageScript,
    id: &str,
    event: Option<&str>,
) -> Vec<String> {
    match event {
        Some(event) => native_scripts(script, id, &NativeReply::Event(event)),
        None => native_scripts(script, id, &NativeReply::Bridge),
    }
}

/// Node harness simulating a page whose CSP blocks string compilation when
/// `strings` is false. Input: JSON `[{id, strings, scripts}]` on stdin.
/// Each script is evaluated separately, like `webview.eval`; parse errors
/// are skipped. Output: JSON map id -> reply payload.
#[cfg(test)]
pub(crate) const NATIVE_HARNESS: &str = r#"
const vm = require('vm');
const cases = JSON.parse(require('fs').readFileSync(0, 'utf8'));
const out = {};
const waits = [];
const run = (ctx, scripts) => {
  for (const script of scripts) {
    try { vm.runInContext(script, ctx); } catch (e) { if (!e || e.name !== 'SyntaxError') throw e; }
  }
};
for (const c of cases) {
  const sandbox = { setTimeout, clearTimeout, Promise, console };
  sandbox.window = sandbox;
  if (c.document) sandbox.document = c.document;
  if (c.location) sandbox.location = Object.assign({ reload() {}, assign() {} }, c.location);
  if (c.pageState) {
    const state = sandbox.__CONNECTOR_PAGE_STATE__ = Object.assign({}, c.pageState);
    for (const [name, age] of Object.entries(state))
      if (name.endsWith('AgoMs')) state[name.replace('AgoMs', 'At')] = Date.now() - age;
  }
  if (c.bridge) sandbox.__CONNECTOR_BRIDGE__ = true;
  sandbox.__CONNECTOR_EFFECTS__ = { mark() { return 0; }, unchangedSince() { return true; } };
  let ctx;
  waits.push(new Promise((resolve) => {
    // With `then`, the first reply is kept and `then` runs in the same page.
    let phase = 0;
    const settle = (reply) => {
      if (phase === 0 && c.then) {
        phase = 1;
        out[c.id] = reply;
        setTimeout(() => run(ctx, c.then), 0);
        return;
      }
      if (phase === 1) { out[c.id].then = reply; resolve(out[c.id]); return; }
      resolve(out[c.id] = reply);
    };
    sandbox.__CONNECTOR_RUN__ = function (id, fn, o) {
      Promise.resolve().then(fn).then(
        (r) => settle({ id, result: r === undefined ? null : r }),
        (e) => settle({ id, error: String(e && e.message || e), effect: o || 'none' }));
    };
    sandbox.__TAURI_INTERNALS__ = { invoke(cmd, args) {
      const p = JSON.parse(args.payload);
      settle(Object.assign({ event: args.event, result: null }, p));
    } };
    // Only for a page that never replies. The time runs while the other pages
    // are set up, which can take seconds on a busy machine.
    setTimeout(() => resolve(out[c.id] = out[c.id] || { timeout: true }), 60000).unref();
  }));
  ctx = vm.createContext(sandbox, { codeGeneration: { strings: c.strings, wasm: false } });
  run(ctx, c.scripts);
}
Promise.all(waits).then(() => { process.stdout.write(JSON.stringify(out)); process.exit(0); });
"#;

/// Run [`NATIVE_HARNESS`]; `None` when node is unavailable.
#[cfg(test)]
pub(crate) fn run_native_harness(cases: &serde_json::Value) -> Option<serde_json::Value> {
    run_in_node(NATIVE_HARNESS, cases)
}

/// Run `script` with `input` as JSON on stdin and parse what it prints;
/// `None` when node is unavailable.
#[cfg(test)]
fn run_in_node(script: &str, input: &serde_json::Value) -> Option<serde_json::Value> {
    use std::io::Write;
    let mut child = std::process::Command::new("node")
        .arg("-e")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(serde_json::from_slice(&output.stdout).unwrap())
}

/// Error reported, with no effect, when no candidate form parsed.
pub const PAGE_SCRIPT_SYNTAX: &str = "page_script_syntax";

/// Native eval scripts for one request: one per candidate, then a final step.
/// Pass code as code and identity as JSON data; template literals are never
/// used, so `${...}` in a script is not interpolated.
fn native_scripts(script: &PageScript, id: &str, reply: &NativeReply<'_>) -> Vec<String> {
    let id = serde_json::to_string(id).expect("strings serialize");
    let (runner, ready) = match reply {
        NativeReply::Bridge => (
            "window.__CONNECTOR_RUN__".to_string(),
            "if(typeof window.__CONNECTOR_RUN__!=='function')return;",
        ),
        NativeReply::Event(event) => {
            let event = serde_json::to_string(event).expect("strings serialize");
            (
                format!(
                    r#"(function(id,fn,o){{
  var ev={event};
  function send(p){{
    var t=window.__TAURI_INTERNALS__;
    // Half an emoji would make the reply unreadable for the host.
    var text=JSON.stringify(p).replace(/\\(?:\\|ud[89a-f]..)/g,function(c){{return c==='\\\\'?c:'\\ufffd'}});
    if(t)t.invoke('plugin:event|emit',{{event:ev,payload:text}});
  }}
  // A script can throw anything, even what fails when it is read.
  function textOf(e){{
    try{{
      var m=typeof e==='string'?e:e.message;
      if(m&&typeof m==='string')return m;
      if(!(e instanceof Error)&&Object.keys(e).length)return JSON.stringify(e)||String(e);
    }}catch(_){{}}
    try{{return String(e)}}catch(_){{return'[unserializable]'}}
  }}
  var fx=window.__CONNECTOR_EFFECTS__,mark=fx?fx.mark():0;
  Promise.resolve().then(fn).then(function(r){{
    var v;try{{JSON.stringify(r);v=r}}catch(_){{v=String(r)}}send({{id:id,result:v}});
  }}).catch(function(e){{
    send({{id:id,error:textOf(e),effect:o||(fx&&fx.unchangedSince(mark)?'none':'possible')}});
  }});
}})"#
                ),
                "",
            )
        }
    };
    let registry = "var g=window.__CONNECTOR_PARSED__;if(!g){g=new Set();try{Object.defineProperty(window,'__CONNECTOR_PARSED__',{value:g,configurable:true})}catch(_){window.__CONNECTOR_PARSED__=g}}";
    let blocked = "var b=window.__CONNECTOR_EVAL_BLOCKED__;if(b===undefined){try{Function('');b=false}catch(_){b=true}}if(b)return;";
    let skip_eval = matches!(reply, NativeReply::Bridge);
    let mut scripts: Vec<String> = script
        .candidates
        .iter()
        // A bridge that reported a blocking CSP cannot use compiling forms.
        .filter(|candidate| !(skip_eval && candidate.needs_eval))
        .map(|candidate| {
            let guard = if candidate.needs_eval { blocked } else { "" };
            format!(
                "(function(){{var id={id};{registry}if(g.has(id))return;{guard}{ready}g.add(id);{runner}(id,async function(){{return (\n{}\n);}});}})()",
                candidate.expression
            )
        })
        .collect();
    let message = serde_json::to_string(&format!(
        "{PAGE_SCRIPT_SYNTAX}: the script could not be parsed as an expression or an async function body (native delivery compiles scripts as code; under a Content Security Policy without 'unsafe-eval', multi-statement scripts need an explicit `return`)"
    ))
    .expect("strings serialize");
    scripts.push(format!(
        "(function(){{var id={id};var g=window.__CONNECTOR_PARSED__;if(g&&g.has(id)){{g.delete(id);return;}}{ready}{runner}(id,function(){{throw new SyntaxError({message});}},'none');}})()"
    ));
    scripts
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Document-start script: page state for the dispatch gate and an early
/// console buffer the bridge drains (see `js/early.js`).
pub fn early_init_script() -> String {
    format!(
        "({})({});",
        include_str!("../js/early.js")
            .trim_end()
            .trim_end_matches(';'),
        include_str!("../js/console-format.js")
            .trim_end()
            .trim_end_matches(';')
    )
}

/// Prefix of the error a gated script reports when it refused to run; the
/// caller's script did not start, so the command is not dispatched.
pub const NOT_RUN: &str = "connector_not_run";

/// Why a page refuses a script that it gets to only after the deadline, for
/// example because its main thread was blocked. The caller knows only that the
/// outcome is unknown, and may have sent the script again.
const TOO_LATE: &str = "execution_timeout";

/// The time in page code that has the window as `w`. An app can replace
/// `Date.now`; the bootstrap keeps the real one.
const PAGE_NOW: &str = "(w.__CONNECTOR_BOOTSTRAP__||Date).now()";

/// How long after `beforeunload`/`pagehide` a document counts as unloading.
/// A navigation that fails before commit leaves the old document live, so
/// the mark must expire; commands then run against it again.
pub const UNLOAD_WINDOW_MS: u64 = 15_000;

/// How long after a page requested a cross-document navigation (see
/// `navRequestedAt` in early.js) the document counts as navigating, until
/// `beforeunload` takes over. Short, because a request an app cancels or
/// that never commits leaves the old document live.
pub const NAV_REQUEST_WINDOW_MS: u64 = 5_000;

/// How long a hint alone (a script's text, see [`navigation_hint`], a followed
/// link or a step through the history) keeps a document navigating where a real
/// navigation would show by then: the page has the Navigation API, or the host
/// sees the load start (macOS).
const NAV_HINT_WINDOW_MS: u64 = 1_000;

/// What a script's text says about replacing the document. Only a hint: text
/// in a string counts too, and the navigation may stay in the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavigationHint {
    /// `location.reload()`: a new document at the same URL.
    Reload,
    /// `location = url` and the like: `#fragment` URLs, which change the
    /// current URL at once, keep the document.
    Url,
}

/// The `Location` methods cannot be patched in the page, and not every engine
/// reports navigations to it, so a script that seems to call one marks the
/// navigation itself once it has run.
fn navigation_hint(script: &str) -> Option<NavigationHint> {
    static CALLS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static DECLARED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // Every command passes here, and few of them name it.
    if !script.contains("location") {
        return None;
    }
    // Without a Unicode `\b`: from the first character outside ASCII on, a
    // pattern with one is searched up to a hundred times slower.
    let calls = CALLS.get_or_init(|| {
        regex::Regex::new(
            r"(?x)
            (?: ^ | [^\w$.] | (?P<owner> [\w$\])]+ ) \s* \??\. \s* )
            location \s* (?:
                \??\. \s* (?: (?P<reload> reload ) | assign | replace ) \s* \(
                | (?: \. \s* href \s* )? = (?: [^=>] | $ )
            )",
        )
        .expect("navigation pattern compiles")
    });
    let is_own_name = std::cell::LazyCell::new(|| {
        let declared = DECLARED.get_or_init(|| {
            regex::Regex::new(r"(?:^|[^\w$.])(?:const|let|var)\s+location(?:[^\w$]|$)")
                .expect("declaration pattern compiles")
        });
        declared.is_match(script)
    });
    let mut hint = None;
    for call in calls.captures_iter(script) {
        // `router.location` and a script's own `location` are not the page's.
        let of_page = match call.name("owner") {
            Some(owner) => matches!(
                owner.as_str(),
                "window" | "document" | "self" | "top" | "parent" | "globalThis"
            ),
            None => !*is_own_name,
        };
        if of_page && call.name("reload").is_some() {
            return Some(NavigationHint::Reload);
        }
        if of_page {
            hint = Some(NavigationHint::Url);
        }
    }
    hint
}

/// Wraps a script (as the argument of the returned expression) to mark the
/// page state once the script settled successfully, so the next command waits
/// for the new document instead of running on the old one.
fn mark_navigation(hint: NavigationHint) -> String {
    let may_leave = match hint {
        NavigationHint::Reload => "",
        // Not when the URL changed at once, or was already the current one.
        NavigationHint::Url => "&&h===before&&s.navStayed===stayed",
    };
    format!(
        "(function(w,before,stayed){{return function(v){{var m=function(){{var s=w.__CONNECTOR_PAGE_STATE__,h=w.location&&w.location.href;if(s{may_leave}){{s.navHintAt={PAGE_NOW};s.navRequestedFrom=h;}}}};if(v&&typeof v.then==='function')return v.then(function(x){{m();return x;}});m();return v;}};}})(window,window.location&&window.location.href,(window.__CONNECTOR_PAGE_STATE__||{{}}).navStayed)"
    )
}

/// Bridge-defined helpers a script may call; such a script also waits for
/// the bridge in the current document.
const BRIDGE_HELPERS: &[&str] = &["__CONNECTOR_SNAPSHOT__", "__CONNECTOR_TAKE_LOGS__"];

/// The page-side check run before a caller's script: a document that is
/// unloading or still parsing, or one missing a bridge helper the script
/// calls, throws [`NOT_RUN`] before the script starts, and so does any from
/// `deadline` on. A URL that changed since a navigation was requested changed
/// inside this document, so it stays. Also notes the command, for work the page
/// only does while used.
fn page_gate(needs_bridge: bool, deadline: Option<u64>) -> String {
    let late = deadline.map_or_else(String::new, |at| format!("if(n>={at})r='{TOO_LATE}';else "));
    let helper = if needs_bridge {
        "else if(w.__CONNECTOR_BRIDGE__!==true)r='helper_missing';"
    } else {
        ""
    };
    let hint_window = if cfg!(target_os = "macos") {
        NAV_HINT_WINDOW_MS.to_string()
    } else {
        format!("(s.navigationEvents?{NAV_HINT_WINDOW_MS}:{NAV_REQUEST_WINDOW_MS})")
    };
    format!(
        "(function(){{var w=window,d=w.document,s=w.__CONNECTOR_PAGE_STATE__,r=null,n={PAGE_NOW};if(s){{s.lastCommandAt=Date.now();if(s.navRequestedFrom!==undefined&&s.navRequestedFrom!==(w.location&&w.location.href))s.navRequestedAt=s.navHintAt=0;}}{late}if(s&&((s.unloadingAt&&n-s.unloadingAt<{UNLOAD_WINDOW_MS})||(s.navRequestedAt&&n-s.navRequestedAt<{NAV_REQUEST_WINDOW_MS})||(s.navHintAt&&n-s.navHintAt<{hint_window})))r='page_navigating';else if(d&&d.readyState==='loading')r='page_loading';{helper}if(r)throw new Error('{NOT_RUN}: '+r);}})()"
    )
}

/// The reason a gated script refused to run, if this error is that refusal.
pub(crate) fn not_run_reason(error: &BridgeError) -> Option<&str> {
    match error {
        BridgeError::ExecutionFailed { error, .. } => error
            .strip_prefix(NOT_RUN)
            .and_then(|rest| rest.strip_prefix(": "))
            .map(str::trim),
        _ => None,
    }
}

/// Generate the JavaScript bridge client code that gets injected into the
/// webview. It can be evaluated as soon as a document is committed: it waits
/// for a parsed DOM, which the bridge needs, but not for images. A page whose
/// CSP blocks the bridge socket then reports itself usable over IPC.
///
/// WebKit renders the first frame of a document at the first layout that
/// follows its parsing, or once its last image arrived. A small page can lack
/// such a layout, and while an image hangs, screenshots and clicks would wait
/// for a frame that never comes. So cause one if there was no frame.
pub fn bridge_init_script(port: u16, window_id: &str) -> String {
    let bridge_key = serde_json::to_string(&crate::identity::bridge_key(window_id))
        .expect("bridge key serializes");
    let window_id = serde_json::to_string(window_id).expect("window label serializes");
    let port = port.to_string();
    let max_reply = MAX_REPLY_BYTES.to_string();
    let parts = [
        ("$BRIDGE_KEY$", bridge_key.as_str()),
        ("$BRIDGE_PORT$", port.as_str()),
        ("$WINDOW_ID$", window_id.as_str()),
        ("$EFFECTS$", include_str!("effects.js")),
        ("$CONSOLE_FORMAT$", include_str!("../js/console-format.js")),
        ("$CAPTURE$", include_str!("capture/page.js")),
        ("$SEMANTIC$", include_str!("semantic/core.js")),
        ("$MAX_REPLY_BYTES$", max_reply.as_str()),
    ];
    let bridge = fill_page_script(include_str!("bridge/page.js"), &parts);
    format!(
        r#"(function(){{
var start=function(){{
{bridge}
var framed=false;
requestAnimationFrame(function(){{framed=true;}});
setTimeout(function(){{
try{{window.__TAURI_INTERNALS__.invoke('plugin:connector|page_ready',{{key:{bridge_key}}}).catch(function(){{}});}}catch(_){{}}
if(!framed&&!document.hidden&&document.readyState==='interactive'){{var box=document.body.appendChild(document.createElement('div'));box.offsetHeight;box.remove();}}
}},{PAGE_READY_DELAY_MS});
}};
if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',start,{{once:true}});else start();
}})();"#
    )
}

/// Head start of the bridge handshake over the IPC report that a page is
/// usable: once a page counts as usable, commands take the eval fallback until
/// its bridge is connected.
const PAGE_READY_DELAY_MS: u64 = 500;

/// Replace each `$NAME$` in `template` once, left to right, so text inside an
/// inserted source is never mistaken for a placeholder.
fn fill_page_script(template: &str, parts: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(
        template.len() + parts.iter().map(|(_, value)| value.len()).sum::<usize>(),
    );
    let mut rest = template;
    while let Some((at, name, value)) = parts
        .iter()
        .filter_map(|(name, value)| rest.find(name).map(|at| (at, *name, *value)))
        .min_by_key(|(at, _, _)| *at)
    {
        out.push_str(&rest[..at]);
        out.push_str(value);
        rest = &rest[at + name.len()..];
    }
    out.push_str(rest);
    out
}

/// A bridge with one registered `main` client whose outgoing commands are
/// readable from the returned receiver.
#[cfg(test)]
pub(crate) async fn test_queued_bridge() -> (Bridge, mpsc::UnboundedReceiver<String>) {
    test_queued_bridge_for("main").await
}

/// [`test_queued_bridge`] with `label` as the only connected page.
#[cfg(test)]
pub(crate) async fn test_queued_bridge_for(
    label: &str,
) -> (Bridge, mpsc::UnboundedReceiver<String>) {
    // Keep transport tests independent of the physical Mac/CI desktop state.
    connector_client::screen::force_screen_locked(Some(Some(false)));
    let (tx, rx) = mpsc::unbounded_channel();
    let bridge = Bridge::with_port(0);
    bridge.connections.lock().unwrap().insert(
        label.into(),
        ConnectionState {
            bridge_key: crate::identity::bridge_key(label),
            conn_id: Some("connection-a".into()),
            revision: 1,
        },
    );
    bridge.clients.lock().await.insert(
        label.into(),
        BridgeClient {
            window_id: label.into(),
            connected_at_ms: 0,
            bridge_key: crate::identity::bridge_key(label),
            conn_id: "connection-a".into(),
            tx,
            eval_blocked: false,
        },
    );
    (bridge, rx)
}

/// Deliver a page message on the connection of the page that
/// [`test_queued_bridge_for`] registered.
#[cfg(test)]
pub(crate) async fn test_page_message(bridge: &Bridge, message: serde_json::Value) {
    let client = {
        let clients = bridge.clients.lock().await;
        let main = clients.get("main").or_else(|| clients.values().next());
        main.expect("a connected page").clone()
    };
    bridge
        .handle_message(&message.to_string(), &client.tx, &client.conn_id)
        .await;
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use serde_json::json;

    async fn queued_bridge() -> (Bridge, mpsc::UnboundedReceiver<String>) {
        super::test_queued_bridge().await
    }

    #[tokio::test]
    async fn connection_pin_stays_current_on_the_same_socket() {
        let (bridge, _rx) = queued_bridge().await;
        let pin = bridge.pin_connection("main").await;
        let clone = pin.clone();
        let client = bridge.clients.lock().await["main"].clone();
        assert!(pin.is_current());
        bridge
            .handle_message(
                &json!({"type":"hello","windowId":"main","bridgeKey":client.bridge_key})
                    .to_string(),
                &client.tx,
                &client.conn_id,
            )
            .await;
        assert!(pin.is_current());
        assert!(clone.is_current());
    }

    #[tokio::test]
    async fn connection_pin_rejects_a_replacement_before_enqueue_or_fallback() {
        let (bridge, mut old_rx) = queued_bridge().await;
        let pin = bridge.pin_connection("main").await;
        let (tx, mut new_rx) = mpsc::unbounded_channel();
        bridge.handle_message(&json!({"type":"hello","windowId":"main","bridgeKey":crate::identity::bridge_key("main")})
                .to_string(),
            &tx, "replacement")
        .await;
        assert!(!pin.is_current());
        assert!(bridge.pin_connection("main").await.is_current());
        let authorize = || pin.is_current();
        // If fallback preparation runs, this lock consumes the deadline and
        // yields a different failure. An invalid pin must reject it first.
        let _app_guard = bridge.app_handle.lock().await;
        let error = bridge
            .execute_js_authorized("write()", 100, "main", "pinned", Some(&authorize))
            .await
            .unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { ref reason, .. }
            if reason.contains("authorization was revoked"))
        );
        assert!(old_rx.try_recv().is_err());
        assert!(new_rx.try_recv().is_err());
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connection_pin_disconnect_only_invalidates_its_own_window() {
        let (bridge, _rx) = queued_bridge().await;
        let label = uuid::Uuid::new_v4().to_string();
        let (tx, _other_rx) = mpsc::unbounded_channel();
        bridge.handle_message(&json!({"type":"hello","windowId":label,"bridgeKey":crate::identity::bridge_key(&label)})
                .to_string(),
            &tx, "other-connection")
        .await;
        let main_pin = bridge.pin_connection("main").await;
        let other_pin = bridge.pin_connection(&label).await;
        assert!(bridge.disconnect_client("main", "connection-a").await);
        assert!(!main_pin.is_current());
        assert!(other_pin.is_current());
        assert!(bridge.pin_connection("main").await.is_current());
        crate::identity::window_destroyed(&label);
    }

    #[tokio::test]
    async fn connection_pin_ignores_a_stale_disconnect_after_replacement() {
        let (bridge, _rx) = queued_bridge().await;
        let original = bridge.pin_connection("main").await;
        let (tx, _new_rx) = mpsc::unbounded_channel();
        bridge.handle_message(&json!({"type":"hello","windowId":"main","bridgeKey":crate::identity::bridge_key("main")})
                .to_string(),
            &tx, "replacement")
        .await;
        let replacement = bridge.pin_connection("main").await;
        assert!(!bridge.disconnect_client("main", "connection-a").await);
        assert!(!original.is_current());
        assert!(replacement.is_current());
        assert_eq!(bridge.clients.lock().await["main"].conn_id, "replacement");
    }

    #[tokio::test]
    async fn connection_pin_for_eval_does_not_revive_after_a_socket_comes_and_goes() {
        let (bridge, _rx) = queued_bridge().await;
        let label = uuid::Uuid::new_v4().to_string();
        let eval_pin = bridge.pin_connection(&label).await;
        assert!(eval_pin.is_current());
        assert!(eval_pin.tx.is_none());
        let (tx, _other_rx) = mpsc::unbounded_channel();
        bridge.handle_message(&json!({"type":"hello","windowId":label,"bridgeKey":crate::identity::bridge_key(&label)})
                .to_string(),
            &tx, "temporary-socket")
        .await;
        bridge.disconnect_client(&label, "temporary-socket").await;
        // Check only after both transitions: observing an invalid intermediate
        // state must not be required for permanent invalidation of the old pin.
        assert!(!eval_pin.is_current());
        let current_eval_pin = bridge.pin_connection(&label).await;
        assert!(current_eval_pin.is_current());
        assert!(current_eval_pin.tx.is_none());
        let authorize = || current_eval_pin.is_current();
        let error = bridge
            .execute_js_authorized("read()", 100, &label, "eval-route", Some(&authorize))
            .await
            .unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { ref reason, .. }
            if reason.contains("App handle not set for eval fallback")),
            "a current no-WS pin must still permit eval preparation: {error}"
        );
        crate::identity::window_destroyed(&label);
        assert!(!current_eval_pin.is_current());
    }

    #[tokio::test]
    async fn connection_pin_rejects_a_closed_sender_before_disconnect_cleanup() {
        let (bridge, rx) = queued_bridge().await;
        let pin = bridge.pin_connection("main").await;
        assert!(pin.is_current());
        drop(rx);
        assert!(!pin.is_current());
        let authorize = || pin.is_current();
        let error = bridge
            .execute_js_authorized("write()", 100, "main", "closed", Some(&authorize))
            .await
            .unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { ref reason, .. }
            if reason.contains("authorization was revoked"))
        );
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connection_pin_is_rechecked_after_waiting_to_enqueue() {
        let (bridge, mut old_rx) = queued_bridge().await;
        let pin = bridge.pin_connection("main").await;
        let (tx, mut new_rx) = mpsc::unbounded_channel();
        let hello = json!({"type":"hello","windowId":"main","bridgeKey":crate::identity::bridge_key("main")})
            .to_string();
        let clients = bridge.clients.lock().await;
        let replacement = bridge.handle_message(&hello, &tx, "replacement");
        tokio::pin!(replacement);
        // Queue replacement first on the fair clients mutex, then dispatch.
        tokio::select! {
            biased;
            _ = &mut replacement => panic!("replacement passed the held clients lock"),
            _ = tokio::task::yield_now() => {}
        }
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let authorize = || {
            checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            pin.is_current()
        };
        let dispatch =
            bridge.execute_js_authorized("write()", 1000, "main", "enqueue-race", Some(&authorize));
        tokio::pin!(dispatch);
        tokio::select! {
            biased;
            _ = &mut dispatch => panic!("dispatch passed the held clients lock"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(checks.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(clients);
        replacement.await;
        let error = dispatch.await.unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { ref reason, .. }
            if reason.contains("authorization was revoked"))
        );
        assert!(checks.load(std::sync::atomic::Ordering::SeqCst) > 1);
        assert!(old_rx.try_recv().is_err());
        assert!(new_rx.try_recv().is_err());
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connection_pin_serializes_eval_authorization_and_injection() {
        let (bridge, _rx) = queued_bridge().await;
        let label = uuid::Uuid::new_v4().to_string();
        let pin = bridge.pin_connection(&label).await;
        let authorize = || pin.is_current();
        let request = DispatchRequest {
            id: "eval-boundary",
            asked: Instant::now(),
            deadline: Instant::now() + Duration::from_secs(1),
            authorize: Some(&authorize),
        };
        let mut injected = false;
        bridge
            .enqueue_eval(&request, || {
                assert!(bridge.clients.try_lock().is_err());
                injected = true;
                Ok(())
            })
            .await
            .unwrap();
        assert!(injected);
        assert!(bridge.clients.try_lock().is_ok());
        let (tx, _new_rx) = mpsc::unbounded_channel();
        bridge.handle_message(&json!({"type":"hello","windowId":label,"bridgeKey":crate::identity::bridge_key(&label)})
                .to_string(),
            &tx, "new-socket")
        .await;
        injected = false;
        let error = bridge
            .enqueue_eval(&request, || {
                injected = true;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(!injected);
        assert!(matches!(error, BridgeError::NotDispatched { .. }));
        assert!(bridge.clients.try_lock().is_ok());
        crate::identity::window_destroyed(&label);
    }

    #[tokio::test]
    async fn connection_pin_destruction_reclaims_unique_window_registrations() {
        let (bridge, _rx) = queued_bridge().await;
        let mut old_pins = Vec::new();
        for _ in 0..16 {
            let label = uuid::Uuid::new_v4().to_string();
            let (tx, _rx) = mpsc::unbounded_channel();
            bridge.handle_message(&json!({"type":"hello","windowId":label,"bridgeKey":crate::identity::bridge_key(&label)})
                    .to_string(),
                &tx, "temporary-socket")
            .await;
            old_pins.push(bridge.pin_connection(&label).await);
            bridge.disconnect_client(&label, "temporary-socket").await;
            // Match the real lib.rs lifecycle order, including the synchronous
            // callback that schedules cleanup on Tauri's async runtime.
            crate::identity::window_destroyed(&label);
            bridge.window_destroyed(&label);
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while bridge.connections.lock().unwrap().len() != 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(bridge.clients.lock().await.len(), 1);
        assert!(old_pins.iter().all(|pin| !pin.is_current()));
        assert!(bridge.pin_connection("main").await.is_current());
    }

    #[tokio::test]
    async fn connection_pin_delayed_destruction_preserves_recreated_eval_window() {
        let (bridge, _rx) = queued_bridge().await;
        let label = uuid::Uuid::new_v4().to_string();
        let old_pin = bridge.pin_connection(&label).await;
        crate::identity::window_destroyed(&label);
        let fresh_pin = bridge.pin_connection(&label).await;
        assert!(fresh_pin.is_current());
        assert!(!old_pin.is_current());
        bridge.remove_destroyed_window(&label).await;
        assert!(fresh_pin.is_current());
        assert!(!old_pin.is_current());
        assert!(bridge.connections.lock().unwrap().contains_key(&label));
        crate::identity::window_destroyed(&label);
        bridge.remove_destroyed_window(&label).await;
        assert!(!fresh_pin.is_current());
        assert!(!bridge.connections.lock().unwrap().contains_key(&label));
    }

    #[tokio::test]
    async fn connection_pin_destroyed_window_rejects_hello_waiting_for_dispatch() {
        let (bridge, _rx) = queued_bridge().await;
        let label = uuid::Uuid::new_v4().to_string();
        let pin = bridge.pin_connection(&label).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let hello = json!({"type":"hello","windowId":label,"bridgeKey":crate::identity::bridge_key(&label)})
            .to_string();
        let clients = bridge.clients.lock().await;
        let registration = bridge.handle_message(&hello, &tx, "late-socket");
        tokio::pin!(registration);
        tokio::select! {
            biased;
            _ = &mut registration => panic!("hello passed the held clients lock"),
            _ = tokio::task::yield_now() => {}
        }
        crate::identity::window_destroyed(&label);
        drop(clients);
        assert!(registration.await.is_none());
        bridge.remove_destroyed_window(&label).await;
        assert!(!pin.is_current());
        assert!(!bridge.clients.lock().await.contains_key(&label));
        assert!(!bridge.connections.lock().unwrap().contains_key(&label));
    }

    async fn simulated_runtime_bridge(
        mode: &'static str,
    ) -> (
        Bridge,
        Arc<StdMutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
        crate::runtime::RuntimeTarget,
    ) {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let scripts = Arc::new(StdMutex::new(Vec::new()));
        let recorded = scripts.clone();
        let target = crate::runtime::RuntimeTarget {
            app_id: "fixture".into(),
            window_id: "main".into(),
            window_instance_id: crate::identity::window_instance_id("main"),
            origin: "https://fixture.invalid".into(),
            url: "https://fixture.invalid/".into(),
        };
        let task = tokio::spawn(async move {
            let mut installed = serde_json::Value::Null;
            while let Some(message) = rx.recv().await {
                let command: serde_json::Value = serde_json::from_str(&message).unwrap();
                let script = command["script"].as_str().unwrap();
                recorded.lock().unwrap().push(script.into());
                let result = if script == crate::runtime::PROBE {
                    json!({"available":true,"suspended":false,"origin":"https://fixture.invalid","url":"https://fixture.invalid/","pageEpoch":"page-a","runtime":installed})
                } else if script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/") {
                    let input = script
                        .split("const c=")
                        .nth(1)
                        .unwrap()
                        .split("; const b=")
                        .next()
                        .unwrap();
                    let encoded = input
                        .strip_prefix("JSON.parse(")
                        .unwrap()
                        .strip_suffix(')')
                        .unwrap();
                    let decoded: String = serde_json::from_str(encoded).unwrap();
                    let configuration: serde_json::Value = serde_json::from_str(&decoded).unwrap();
                    if mode == "install_failure" {
                        json!({"ready":false,"error":"fixture install fault"})
                    } else {
                        installed = json!({"ready":true,"context":configuration["context"],"runtimeProtocolVersion":1});
                        installed.clone()
                    }
                } else {
                    json!({"ok":true,"dispatched":true})
                };
                let client = worker.clients.lock().await["main"].clone();
                let response = if mode == "business_error"
                    && script != crate::runtime::PROBE
                    && !script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/")
                {
                    json!({"id":command["id"],"error":"runtime_missing helper exception after side effect"})
                } else {
                    json!({"id":command["id"],"result":result})
                };
                worker
                    .handle_message(&response.to_string(), &client.tx, &client.conn_id)
                    .await;
            }
        });
        (bridge, scripts, task, target)
    }

    #[tokio::test]
    async fn warm_runtime_transports_one_bundle_for_twenty_operations() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("ready").await;
        for index in 0..20 {
            bridge
                .runtime
                .execute(
                    &bridge,
                    &target,
                    "workflow",
                    json!({"cmd":"execute"}),
                    1000,
                    &format!("operation-{index}"),
                )
                .await
                .unwrap();
        }
        let scripts = scripts.lock().unwrap();
        assert_eq!(
            scripts
                .iter()
                .filter(|script| script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/"))
                .count(),
            1
        );
        assert_eq!(
            scripts.len(),
            22,
            "one probe, one bundle and twenty short commands"
        );
        assert!(
            scripts
                .iter()
                .filter(|script| !script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/"))
                .all(|script| script.len() < 4096)
        );
        let metrics = bridge.runtime.diagnostics();
        assert_eq!(metrics["installSuccesses"], 1);
        assert_eq!(metrics["runtimeReuses"], 19);
        assert!(metrics["bundleBytesSent"].as_u64().unwrap() > 10000);
        assert!(metrics["commandBytesSent"].as_u64().unwrap() > 0);
        assert!(bridge.pending.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn concurrent_runtime_preparation_is_single_flight() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("ready").await;
        let mut joins = Vec::new();
        for index in 0..12 {
            let bridge = bridge.clone();
            let target = target.clone();
            joins.push(tokio::spawn(async move {
                bridge
                    .runtime
                    .ensure(
                        &bridge,
                        &target,
                        Instant::now() + Duration::from_secs(2),
                        &format!("prepare-{index}"),
                    )
                    .await
                    .unwrap()
            }));
        }
        let mut contexts = Vec::new();
        for join in joins {
            contexts.push(join.await.unwrap());
        }
        assert!(contexts.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(
            scripts
                .lock()
                .unwrap()
                .iter()
                .filter(|script| script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/"))
                .count(),
            1
        );
        task.abort();
    }

    #[tokio::test]
    async fn stale_operation_context_never_enters_business_transport() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("ready").await;
        let error = bridge
            .runtime
            .execute(
                &bridge,
                &target,
                "picker",
                json!({"cmd":"status","context":{"pageEpoch":"obsolete"}}),
                1000,
                "old-picker",
            )
            .await
            .unwrap_err();
        assert!(!error.is_dispatched());
        assert_eq!(
            scripts.lock().unwrap().len(),
            2,
            "only probe and installer were sent"
        );
        task.abort();
    }

    #[tokio::test]
    async fn stale_fully_bound_cleanup_never_installs_a_new_runtime() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("ready").await;
        for (module, field) in [
            ("picker", "context"),
            ("ipcCapture", "context"),
            ("geometry", "expectedContext"),
            ("workflow", "context"),
        ] {
            let mut args = json!({"cmd":"cleanup"});
            args[field] = json!({"pageEpoch":"old-page","runtimeId":"old-runtime"});
            let error = bridge
                .runtime
                .execute(
                    &bridge,
                    &target,
                    module,
                    args,
                    1000,
                    &format!("cleanup-{module}"),
                )
                .await
                .unwrap_err();
            assert!(!error.is_dispatched());
        }
        assert_eq!(bridge.runtime.diagnostics()["installAttempts"], 0);
        assert_eq!(bridge.runtime.diagnostics()["bundleBytesSent"], 0);
        assert_eq!(
            scripts.lock().unwrap().len(),
            4,
            "one readonly probe per bound followup"
        );
        assert!(
            scripts
                .lock()
                .unwrap()
                .iter()
                .all(|script| script == crate::runtime::PROBE)
        );
        task.abort();
    }

    #[tokio::test]
    async fn matching_fully_bound_operation_reuses_existing_runtime_without_install() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("ready").await;
        let context = bridge
            .runtime
            .ensure(
                &bridge,
                &target,
                Instant::now() + Duration::from_secs(1),
                "initial",
            )
            .await
            .unwrap();
        let result = bridge
            .runtime
            .execute(
                &bridge,
                &target,
                "workflow",
                json!({"cmd":"execute","context":context}),
                1000,
                "bound-operation",
            )
            .await
            .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(bridge.runtime.diagnostics()["installAttempts"], 1);
        assert_eq!(
            scripts.lock().unwrap().len(),
            3,
            "cold probe+install then the bound dispatch"
        );
        task.abort();
    }

    #[tokio::test]
    async fn anonymous_capability_views_match_without_installation_or_private_state() {
        let (bridge, mut rx) = queued_bridge().await;
        let directory = std::env::temp_dir().join(format!(
            "connector-capability-test-{}",
            uuid::Uuid::new_v4()
        ));
        let state = crate::state::PluginState::new(directory.clone()).unwrap();
        state
            .set_pointed_element(
                json!({"text":"private-capability-test-marker","pickerId":"private-handle"}),
            )
            .await;
        let bridge_status = bridge.status().await;
        let workflow =
            crate::workflow::call("workflow_capabilities", &json!({}), &bridge, None, &state)
                .await
                .unwrap();
        assert_eq!(bridge_status["inspection"], workflow["inspection"]);
        assert_eq!(
            bridge_status["inspection"],
            crate::capabilities::inspection()
        );
        assert!(
            !workflow["ops"]
                .as_array()
                .unwrap()
                .contains(&json!("webview_select_element"))
        );
        assert!(
            !workflow
                .to_string()
                .contains("private-capability-test-marker")
        );
        assert!(!workflow.to_string().contains("private-handle"));
        assert!(rx.try_recv().is_err());
        assert_eq!(bridge.runtime.diagnostics()["installAttempts"], 0);
        drop(state);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn failed_installation_is_shared_and_not_repeated_in_same_document() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("install_failure").await;
        for index in 0..8 {
            let error = bridge
                .runtime
                .ensure(
                    &bridge,
                    &target,
                    Instant::now() + Duration::from_secs(1),
                    &format!("failed-{index}"),
                )
                .await
                .unwrap_err();
            assert!(!error.is_dispatched());
        }
        assert_eq!(
            scripts
                .lock()
                .unwrap()
                .iter()
                .filter(|script| script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/"))
                .count(),
            1
        );
        assert_eq!(bridge.runtime.diagnostics()["installAttempts"], 1);
        task.abort();
    }

    #[tokio::test]
    async fn runtime_business_error_is_never_reprepared_or_replayed() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("business_error").await;
        let error = bridge
            .runtime
            .execute(
                &bridge,
                &target,
                "workflow",
                json!({"cmd":"execute"}),
                1000,
                "write",
            )
            .await
            .unwrap_err();
        assert!(error.is_dispatched());
        assert!(error.to_string().contains("runtime_missing helper"));
        assert_eq!(
            scripts.lock().unwrap().len(),
            3,
            "probe, bundle, exactly one business dispatch"
        );
        task.abort();
    }

    #[tokio::test]
    async fn revocation_during_install_prevents_final_business_dispatch() {
        let (bridge, scripts, task, target) = simulated_runtime_bridge("ready").await;
        let authorized = || bridge.runtime.diagnostics()["installSuccesses"] == 0;
        let error = bridge
            .runtime
            .execute_authorized(
                &bridge,
                &target,
                "workflow",
                json!({"cmd":"execute"}),
                1000,
                "revoked-write",
                Some(&authorized),
            )
            .await
            .unwrap_err();
        assert!(!error.is_dispatched());
        assert!(error.to_string().contains("authorization"));
        assert_eq!(
            scripts.lock().unwrap().len(),
            2,
            "probe and preparation only"
        );
        assert!(bridge.pending.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn health_separates_transport_from_unavailable_runtime_without_repair() {
        let (bridge, mut rx) = queued_bridge().await;
        let health = crate::health::query(&bridge, &json!({"depth":"runtime","timeoutMs":100}))
            .await
            .unwrap();
        assert_eq!(health["checks"]["transport"]["status"], "responsive");
        // No page bridge: unavailable, or starting during the startup grace.
        let runtime = health["checks"]["runtime"]["status"].as_str().unwrap();
        assert!(["unavailable", "starting"].contains(&runtime), "{health}");
        if runtime == "starting" {
            assert_eq!(health["conclusion"], "runtime_starting");
            assert!(health["retryAfterMs"].as_u64().is_some());
        }
        assert_eq!(health["executionReplayed"], false);
        assert!(rx.try_recv().is_err());
        assert_eq!(bridge.runtime.diagnostics()["installAttempts"], 0);
        for invalid in [
            json!({"depth":"reload"}),
            json!({"depth":42}),
            json!({"timeoutMs":99}),
            json!({"timeoutMs":10001}),
            json!({"windowId":""}),
            json!({"script":"business()"}),
        ] {
            assert!(crate::health::query(&bridge, &invalid).await.is_err());
        }
        let anonymous = bridge.status().await.to_string();
        assert!(!anonymous.contains("title"));
        assert!(!anonymous.contains("url"));
        assert!(!anonymous.contains("workspace"));
    }

    #[tokio::test]
    async fn bridge_hello_requires_host_window_binding() {
        let (bridge, _main_rx) = queued_bridge().await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let label = uuid::Uuid::new_v4().to_string();
        let key = crate::identity::bridge_key(&label);
        let invalid = json!({"type":"hello","windowId":label,"bridgeKey":"forged"}).to_string();
        assert!(
            bridge
                .handle_message(&invalid, &tx, "untrusted")
                .await
                .is_none()
        );
        let valid = json!({"type":"hello","windowId":label,"bridgeKey":key}).to_string();
        assert!(bridge.handle_message(&valid, &tx, "bound").await.is_some());
        crate::identity::page_navigation(&label);
        assert!(
            bridge
                .handle_message(&valid, &tx, "stale-document")
                .await
                .is_none()
        );
        crate::identity::window_destroyed(&label);
    }

    #[tokio::test]
    async fn ws_exception_does_not_attempt_eval_replay() {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("writeThenThrow()", 1000, "main")
                .await
        });
        let command: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        let client = bridge.clients.lock().await["main"].clone();
        bridge
            .handle_message(
                &json!({"id": command["id"], "error": "fixture exception"}).to_string(),
                &client.tx,
                &client.conn_id,
            )
            .await;
        let error = task.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("fixture exception"), "{error}");
        assert!(rx.try_recv().is_err());
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ws_timeout_does_not_attempt_eval_replay() {
        let (bridge, mut rx) = queued_bridge().await;
        let error = bridge
            .execute_js_for_window_typed("slowWrite()", 100, "main")
            .await
            .unwrap_err()
            .to_string();
        let command: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert!(error.contains("outcome_unknown"), "{error}");
        assert!(error.contains(command["id"].as_str().unwrap()), "{error}");
        assert!(rx.try_recv().is_err());
        // The timed-out request stays registered so a late result can settle it,
        // but bridge_status no longer counts it as an in-flight request.
        assert!(
            bridge
                .pending
                .lock()
                .unwrap()
                .contains_key(command["id"].as_str().unwrap())
        );
        let status = bridge.status().await;
        assert_eq!(status["pending"], 0, "{status}");
        assert_eq!(status["awaitingLateResult"], 1, "{status}");
    }

    async fn late_settlement_after_timeout(
        script: &PageScript,
        page_result: serde_json::Value,
    ) -> (String, crate::workflow::resources::LateOutcome) {
        let (bridge, mut rx) = queued_bridge().await;
        let (seen_tx, seen_rx) = oneshot::channel();
        let seen_tx = StdMutex::new(Some(seen_tx));
        bridge.set_late_settlement_hook(Arc::new(move |id, outcome| {
            if let Some(tx) = seen_tx.lock().unwrap().take() {
                let _ = tx.send((id.to_string(), outcome));
            }
        }));
        let error = bridge
            .execute_page_script(script, 100, "main", "slow-write", None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, BridgeError::DispatchedOutcomeUnknown { .. }),
            "{error:?}"
        );
        let command: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        let id = command["id"].as_str().unwrap().to_string();
        let mut message = page_result;
        message["id"] = json!(id);
        super::test_page_message(&bridge, message).await;
        let (seen_id, outcome) = tokio::time::timeout(Duration::from_secs(5), seen_rx)
            .await
            .expect("late settlement reported")
            .unwrap();
        assert_eq!(seen_id, id);
        assert!(bridge.pending.lock().unwrap().is_empty());
        (seen_id, outcome)
    }

    #[tokio::test]
    async fn a_late_page_result_reports_success_after_timeout() {
        use crate::workflow::resources::LateOutcome;
        let script = PageScript::trusted("slowWrite()");
        let (_, outcome) = late_settlement_after_timeout(&script, json!({"result": 1})).await;
        assert_eq!(outcome, LateOutcome::Succeeded);
    }

    #[tokio::test]
    async fn a_late_failure_is_reported_with_what_the_page_says_of_its_effect() {
        use crate::workflow::resources::LateOutcome;
        let script = PageScript::trusted("slowWrite()");
        let thrown = |effect| json!({"error": "boom", "effect": effect});
        let (_, outcome) = late_settlement_after_timeout(&script, thrown("none")).await;
        assert_eq!(outcome, LateOutcome::FailedWithoutEffect);
        let (_, outcome) = late_settlement_after_timeout(&script, thrown("possible")).await;
        assert_eq!(outcome, LateOutcome::Failed);
    }

    #[tokio::test]
    async fn a_step_the_page_refused_late_did_not_succeed() {
        use crate::workflow::resources::LateOutcome;
        let refusal = json!({"ok": false, "dispatched": false, "phase": "pre_dispatch",
            "error": {"code": "deadline_expired", "stage": "preparing", "message": "too late"}});
        let own = PageScript::trusted("slowWrite()");
        let callers = PageScript::with_inline("slowWrite()".into(), Vec::new());
        // The value of a caller's own script is never read as a failure.
        for (script, expected) in [
            (&own, LateOutcome::FailedWithoutEffect),
            (&callers, LateOutcome::Succeeded),
        ] {
            let (_, outcome) =
                late_settlement_after_timeout(script, json!({"result": refusal})).await;
            assert_eq!(outcome, expected, "{script:?}");
        }

        for (answer, expected) in [
            (
                json!({"ok": false, "dispatched": true, "error": {"code": "execution_failed"}}),
                LateOutcome::Failed,
            ),
            (
                json!({"code": "target_changed", "error": "gone", "dispatched": true, "effect": "possible"}),
                LateOutcome::Failed,
            ),
            (
                json!({"code": "target_changed", "error": "gone", "dispatched": true, "effect": "none"}),
                LateOutcome::FailedWithoutEffect,
            ),
            (
                json!({"ok": false, "error": "disk full"}),
                LateOutcome::Failed,
            ),
            (
                json!({"ok": true, "dispatched": true, "data": {"error": "a field of the page"}}),
                LateOutcome::Succeeded,
            ),
            (
                json!({"ok": true, "dispatched": false, "data": "read"}),
                LateOutcome::Succeeded,
            ),
        ] {
            assert_eq!(
                super::late_outcome(&Ok(answer.clone()), true),
                expected,
                "{answer}"
            );
        }
    }

    /// A blocked page used to make a click long after its caller had given up,
    /// and perhaps clicked again.
    #[tokio::test]
    async fn a_script_that_the_page_gets_to_after_its_deadline_does_not_run() {
        let (bridge, mut rx) = queued_bridge().await;
        let (settled_tx, mut settled) = mpsc::unbounded_channel();
        bridge.set_late_settlement_hook(Arc::new(move |_, outcome| {
            let _ = settled_tx.send(outcome);
        }));
        // What a page answers that gets to a command at `now`, while the app
        // has replaced `Date.now`.
        let answer = |command: &serde_json::Value, now: u64, app_clock: u64| {
            let clocks = format!(
                "window.__CONNECTOR_BOOTSTRAP__ = {{ now: () => {now} }}; Date.now = () => {app_clock};"
            );
            let script = PageScript::trusted(command["script"].as_str().unwrap());
            let mut scripts = vec![clocks];
            scripts.extend(test_native_scripts(&script, "id", Some("evt")));
            let page = json!([{"id": "page", "strings": false, "scripts": scripts}]);
            let mut answer = run_native_harness(&page)?["page"].take();
            answer["id"] = command["id"].clone();
            Some(answer)
        };

        let error = bridge
            .execute_js_for_window_typed("window.ran = true", 100, "main")
            .await
            .unwrap_err();
        let given_up = now_ms();
        assert!(
            matches!(error, BridgeError::DispatchedOutcomeUnknown { .. }),
            "{error}"
        );
        let command = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        let Some(refusal) = answer(&command, given_up, 0) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        assert_eq!(refusal["error"], format!("{NOT_RUN}: {TOO_LATE}"));
        super::test_page_message(&bridge, refusal).await;
        let outcome = settled.recv().await.unwrap();
        assert_eq!(
            outcome,
            crate::workflow::resources::LateOutcome::FailedWithoutEffect
        );
        assert!(outcome.releases_quarantine());

        for timeout_ms in [60_000, u64::MAX] {
            let run = bridge.execute_js_for_window_typed("window.ran = true", timeout_ms, "main");
            let page = async {
                let command = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                let reply = answer(&command, now_ms(), given_up + 3_600_000).unwrap();
                assert_eq!(reply["result"], true, "{timeout_ms}: {reply}");
                super::test_page_message(&bridge, reply).await;
            };
            assert_eq!(tokio::join!(run, page).0.unwrap(), true);
        }
    }

    #[tokio::test]
    async fn typed_calls_require_the_exact_window_label() {
        let (bridge, mut rx) = queued_bridge().await;
        {
            let mut clients = bridge.clients.lock().await;
            let mut client = clients.remove("main").unwrap();
            client.window_id = "secondary".into();
            clients.insert("secondary".into(), client);
        }
        let error = bridge
            .execute_js_for_window_typed("write()", 100, "main")
            .await
            .unwrap_err();
        assert!(matches!(error, BridgeError::NotDispatched { .. }));
        assert!(
            rx.try_recv().is_err(),
            "strict targeting must not dispatch into the sole other window"
        );
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ws_slow_completion_waits_beyond_the_old_two_second_limit() {
        let (bridge, mut rx) = queued_bridge().await;
        let remote = bridge.clone();
        let effects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = effects.clone();
        let responder = tokio::spawn(async move {
            let command: serde_json::Value =
                serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(2100)).await;
            let client = remote.clients.lock().await["main"].clone();
            remote
                .handle_message(
                    &json!({"id": command["id"], "result": {"saved": true}}).to_string(),
                    &client.tx,
                    &client.conn_id,
                )
                .await;
            assert!(rx.try_recv().is_err());
        });
        let result = bridge
            .execute_js_for_window_typed("slowWrite()", 5000, "main")
            .await
            .unwrap();
        assert_eq!(result, json!({"saved": true}));
        responder.await.unwrap();
        assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejected_ws_enqueue_cleans_up_and_allows_eval_with_same_id() {
        let (bridge, rx) = queued_bridge().await;
        drop(rx);
        let request = DispatchRequest {
            id: "logical-id",
            asked: Instant::now(),
            deadline: Instant::now() + Duration::from_secs(1),
            authorize: None,
        };
        let error = bridge
            .execute_js_ws(&PageScript::trusted("write()"), "main", &request)
            .await
            .unwrap_err();
        assert!(matches!(error, BridgeError::NotDispatched { .. }));
        assert_eq!(error.request_id(), "logical-id");
        assert!(!error.is_dispatched());
        assert!(bridge.pending.lock().unwrap().is_empty());
        let error = bridge
            .execute_js_for_window_with_request_id("write()", 1000, "main", "logical-id")
            .await
            .unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { ref reason, .. } if reason.contains("App handle not set"))
        );
        assert_eq!(error.request_id(), "logical-id");
    }

    #[tokio::test]
    async fn fallback_does_not_reset_a_spent_deadline() {
        let (bridge, rx) = queued_bridge().await;
        drop(rx);
        // Hold the fallback prerequisite so it must consume the remaining budget.
        let _app_guard = bridge.app_handle.lock().await;
        let error = bridge
            .execute_js_for_window_with_request_id("write()", 2, "main", "same-id")
            .await
            .unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { ref reason, .. } if reason.to_ascii_lowercase().contains("deadline expired"))
        );
        assert_eq!(error.request_id(), "same-id");
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dropping_bridge_waiter_cleans_up_without_replaying_or_cancelling() {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("write()", 5000, "main")
                .await
        });
        rx.recv().await.unwrap();
        assert_eq!(bridge.pending.lock().unwrap().len(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(bridge.pending.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn disconnect_rejects_only_its_own_pending_requests_as_unknown() {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_with_request_id("write()", 5000, "main", "write-id")
                .await
        });
        rx.recv().await.unwrap();
        let (other_tx, _other_rx) = oneshot::channel();
        bridge.pending.lock().unwrap().insert(
            "other-id".into(),
            PendingRequest {
                conn_id: "connection-b".into(),
                registration_id: uuid::Uuid::new_v4(),
                tx: other_tx,
                awaiting_late_result: false,
            },
        );
        reject_connection_pending(&bridge.pending, "connection-a");
        let error = task.await.unwrap().unwrap_err();
        assert!(matches!(
            error,
            BridgeError::DispatchedOutcomeUnknown { .. }
        ));
        assert_eq!(error.request_id(), "write-id");
        assert!(error.is_dispatched());
        assert!(bridge.pending.lock().unwrap().contains_key("other-id"));
    }

    #[tokio::test]
    async fn stale_connection_cannot_resolve_another_connections_operation() {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_with_request_id("write()", 1000, "main", "write-id")
                .await
        });
        rx.recv().await.unwrap();
        let client = bridge.clients.lock().await["main"].clone();
        let result = json!({"id":"write-id", "result":"saved"}).to_string();
        bridge
            .handle_message(&result, &client.tx, "stale-connection")
            .await;
        assert_eq!(bridge.pending.lock().unwrap().len(), 1);
        bridge
            .handle_message(&result, &client.tx, &client.conn_id)
            .await;
        assert_eq!(task.await.unwrap().unwrap(), json!("saved"));
    }

    #[tokio::test]
    async fn duplicate_inflight_id_does_not_replace_waiter_or_dispatch_twice() {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_with_request_id("write()", 1000, "main", "write-id")
                .await
        });
        rx.recv().await.unwrap();
        let error = bridge
            .execute_js_for_window_with_request_id("write()", 1000, "main", "write-id")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            BridgeError::DispatchedOutcomeUnknown { .. }
        ));
        assert_eq!(bridge.pending.lock().unwrap().len(), 1);
        assert!(rx.try_recv().is_err());
        task.abort();
        let _ = task.await;
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cleanup_guard_runs_on_error_and_future_drop() {
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let counter = active.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = CleanupGuard(Some(|| {
                counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }));
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();
        task.abort();
        let _ = task.await;
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
        let mut cleaned = false;
        let mut fail = || -> Result<(), ()> {
            let _guard = CleanupGuard(Some(|| {
                cleaned = true;
            }));
            Err(())?;
            Ok(())
        };
        assert!(fail().is_err());
        assert!(cleaned);
    }

    #[test]
    fn generated_page_scripts_are_valid_javascript() {
        let Ok(probe) = std::process::Command::new("node").arg("--version").output() else {
            eprintln!("node unavailable; skipping generated script syntax check");
            return;
        };
        assert!(probe.status.success());
        let directory = std::env::temp_dir().join(format!("bridge-js-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        for (name, source) in [("init.js", bridge_init_script(9555, "main"))]
            .into_iter()
            .chain(
                test_native_scripts(
                    &PageScript::trusted("(async () => 1)()"),
                    "id",
                    Some("event"),
                )
                .into_iter()
                .chain(test_native_scripts(
                    &PageScript::with_inline("1".into(), vec!["2".into()]),
                    "id",
                    None,
                ))
                .enumerate()
                .map(|(index, source)| {
                    (
                        Box::leak(format!("native-{index}.js").into_boxed_str()) as &str,
                        source,
                    )
                }),
            )
        {
            let path = directory.join(name);
            std::fs::write(&path, source).unwrap();
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                check.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// R2-4: the console buffer is capped at 500 entries and shifts; pending
    /// logs must still be handed over (on demand and by the periodic push)
    /// after it is full, and each entry exactly once.
    #[test]
    fn console_logs_keep_flushing_after_the_buffer_is_full() {
        let Ok(probe) = std::process::Command::new("node").arg("--version").output() else {
            eprintln!("node unavailable; skipping console flush check");
            return;
        };
        assert!(probe.status.success());
        let directory = std::env::temp_dir().join(format!("bridge-logs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let init = directory.join("init.js");
        let runner = directory.join("probe.cjs");
        std::fs::write(&init, bridge_init_script(9555, "main")).unwrap();
        std::fs::write(&runner, PROBE).unwrap();
        let output = std::process::Command::new("node")
            .arg(&runner)
            .arg(&init)
            .output()
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            result,
            json!({"first": 500, "firstHead": "line 20", "second": ["after cap"], "third": 0})
        );
        const PROBE: &str = r#"const fs = require('fs');
const src = fs.readFileSync(process.argv[2], 'utf8');
const any = () => new Proxy(function () {}, { get: (t, k) => k === Symbol.toPrimitive ? () => '' : k === 'then' ? undefined : any(), apply: () => any(), construct: () => any() });
const ctx = { console: { log() {}, warn() {}, error() {}, info() {}, debug() {} }, setTimeout() { return 0; }, clearTimeout() {}, setInterval() { return 0; }, clearInterval() {},
  MutationObserver: class { observe() {} }, addEventListener() {}, removeEventListener() {},
  __TAURI_INTERNALS__: { invoke() { return Promise.resolve(); } } };
ctx.window = ctx; ctx.top = ctx; ctx.self = ctx;
const scope = new Proxy(ctx, {
  has: () => true,
  get: (t, k) => k === Symbol.unscopables ? undefined : k in t ? t[k] : k in globalThis ? globalThis[k] : any(),
});
new Function('scope', 'with (scope) {' + src + '}')(scope);
for (let i = 0; i < 520; i++) ctx.console.log('line ' + i);
const first = ctx.__CONNECTOR_TAKE_LOGS__();
ctx.console.log('after cap');
const second = ctx.__CONNECTOR_TAKE_LOGS__();
process.stdout.write(JSON.stringify({ first: first.length, firstHead: first[0].message, second: second.map(e => e.message), third: ctx.__CONNECTOR_TAKE_LOGS__().length }));
"#;
    }

    /// git-strata #8: a command that reaches a document which is unloading,
    /// still parsing, or missing the helper it calls refuses before the
    /// caller's script starts; a settled document runs it.
    #[test]
    fn gated_scripts_refuse_to_start_in_a_navigating_or_unready_document() {
        let plain = PageScript::trusted("(window.ran = (window.ran || 0) + 1, 7)").gated(None);
        let helper = PageScript::trusted("window.__CONNECTOR_SNAPSHOT__({})").gated(None);
        let ready = json!({"readyState": "complete"});
        let loading = json!({"readyState": "loading"});
        let case = |id: &str,
                    script: &PageScript,
                    document: &serde_json::Value,
                    state: serde_json::Value,
                    bridge: bool,
                    event: Option<&str>| {
            json!({"id": id, "strings": false, "document": document, "pageState": state, "bridge": bridge,
                "scripts": test_native_scripts(script, id, event)})
        };
        let cases = json!([
            case(
                "settled",
                &plain,
                &ready,
                json!({"unloadingAt": 0}),
                false,
                Some("evt")
            ),
            case(
                "reloading",
                &plain,
                &ready,
                json!({"unloadingAgoMs": 10}),
                true,
                None
            ),
            case(
                "expired",
                &plain,
                &ready,
                json!({"unloadingAgoMs": UNLOAD_WINDOW_MS + 1000}),
                false,
                Some("evt")
            ),
            case(
                "parsing",
                &plain,
                &loading,
                json!({"unloadingAt": 0}),
                false,
                Some("evt")
            ),
            case(
                "nav-requested",
                &plain,
                &ready,
                json!({"unloadingAt": 0, "navRequestedAgoMs": 10}),
                true,
                None
            ),
            case(
                "nav-request-expired",
                &plain,
                &ready,
                json!({"unloadingAt": 0, "navRequestedAgoMs": NAV_REQUEST_WINDOW_MS + 1000}),
                false,
                Some("evt")
            ),
            case(
                "no-helper",
                &helper,
                &ready,
                json!({"unloadingAt": 0}),
                false,
                Some("evt")
            ),
        ]);
        let Some(out) = run_native_harness(&cases) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        assert_eq!(out["settled"]["result"], json!(7));
        assert_eq!(
            out["expired"]["result"],
            json!(7),
            "a failed navigation must not block forever"
        );
        assert_eq!(
            out["nav-request-expired"]["result"],
            json!(7),
            "a cancelled navigation request must not block forever"
        );
        for (id, reason) in [
            ("reloading", "page_navigating"),
            ("nav-requested", "page_navigating"),
            ("parsing", "page_loading"),
            ("no-helper", "helper_missing"),
        ] {
            assert_eq!(
                out[id]["error"],
                json!(format!("{NOT_RUN}: {reason}")),
                "{id}: {}",
                out[id]
            );
            assert_eq!(out[id]["effect"], json!("none"), "{id}");
        }
        let error = BridgeError::ExecutionFailed {
            request_id: "r".into(),
            error: format!("{NOT_RUN}: page_navigating"),
            effect: connector_client::outcome::EffectStatus::None,
        };
        assert_eq!(not_run_reason(&error), Some("page_navigating"));
        // Runtime protocol scripts keep their own epoch checks and are not gated.
        assert_eq!(
            PageScript::trusted(crate::runtime::PROBE).gated(None).ws,
            crate::runtime::PROBE
        );
    }

    /// git-strata #8 remainder: a script that calls `location.reload()`
    /// marks the document as navigating once it ran, so the next command is
    /// refused (and retried) instead of being answered by the old page.
    #[test]
    fn scripts_that_request_navigation_mark_the_document_navigating() {
        for (script, hint) in [
            (
                "window.__old='X'; location.reload()",
                NavigationHint::Reload,
            ),
            (
                "setTimeout(()=>location.reload(),50); 1",
                NavigationHint::Reload,
            ),
            ("window?.location?.reload()", NavigationHint::Reload),
            ("location.href = '/next'", NavigationHint::Url),
            ("if(a)location='/next'", NavigationHint::Url),
            ("window.location='/x'", NavigationHint::Url),
            ("location.assign('/a')", NavigationHint::Url),
            ("document.location.replace('/b')", NavigationHint::Url),
            ("say('中文'); location.reload()", NavigationHint::Reload),
            (
                "const location中 = 1, location$ = 2; location.reload()",
                NavigationHint::Reload,
            ),
            (
                "const location = useRouter(); window.location.href = '/x'",
                NavigationHint::Url,
            ),
        ] {
            assert_eq!(navigation_hint(script), Some(hint), "{script}");
        }
        for script in [
            "location.href",
            "location.href === '/x'",
            "[window.__old, performance.timeOrigin]",
            "history.pushState({}, '', '/x')",
            "mylocation = 1",
            "const location = useRouter(); location.push('/x')",
            "let location = 'Paris'; location = 'Rome'",
            // early.js sees the call itself.
            "history.go(-1)",
            "user.location = 'Paris'",
            "rows[0].location.replace('a', 'b')",
            "items.map(location => location.pathname)",
            "$location = 1",
            "日志location = 1",
            "日志.location = 1",
        ] {
            assert_eq!(navigation_hint(script), None, "{script}");
        }
        let reload = PageScript::trusted("(window.__old='X', location.reload(), 1)").gated(None);
        let cases = json!([
            {"id": "mark", "strings": false, "document": {"readyState": "interactive"},
             "pageState": {"unloadingAt": 0, "navRequestedAt": 0}, "bridge": false,
             "location": true,
             "scripts": test_native_scripts(&reload, "mark", Some("evt")),
             "then": test_native_scripts(&PageScript::trusted("window.__old").gated(None), "after", Some("evt2"))},
        ]);
        let Some(out) = run_native_harness(&cases) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        assert_eq!(out["mark"]["result"], json!(1), "{}", out["mark"]);
        assert_eq!(
            out["mark"]["then"]["error"],
            json!(format!("{NOT_RUN}: page_navigating")),
            "the old page must not answer the next command: {}",
            out["mark"]
        );
        assert!(!reload.ws.is_empty());
    }

    /// The host retries a refused command (nothing ran) until the page is
    /// ready, never retries a script that ran and failed, and reports a
    /// clear not-dispatched error when the page stays unready.
    #[tokio::test]
    async fn refused_commands_wait_for_the_page_and_executed_failures_are_never_replayed() {
        let (bridge, mut rx) = queued_bridge().await;
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("document.title", 2000, "main")
                .await
        });
        for reply in [
            json!({"error": format!("{NOT_RUN}: page_navigating"), "effect": "none"}),
            json!({"error": format!("{NOT_RUN}: page_loading"), "effect": "none"}),
            json!({"result": "new page"}),
        ] {
            let command: serde_json::Value =
                serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            assert!(
                command["script"].as_str().unwrap().contains(NOT_RUN),
                "every attempt is gated"
            );
            let mut message = reply;
            message["id"] = command["id"].clone();
            super::test_page_message(&bridge, message).await;
        }
        assert_eq!(task.await.unwrap().unwrap(), json!("new page"));

        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("mutate()", 2000, "main")
                .await
        });
        let command: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        super::test_page_message(
            &bridge,
            json!({"id": command["id"], "error": "boom", "effect": "none"}),
        )
        .await;
        assert!(matches!(
            task.await.unwrap(),
            Err(BridgeError::ExecutionFailed { .. })
        ));
        assert!(
            rx.try_recv().is_err(),
            "a script that ran is never sent again"
        );

        for (refusal, was) in [
            ("page_navigating", "navigating away or too busy to answer"),
            (TOO_LATE, "too busy"),
        ] {
            let refuse = async {
                while let Some(raw) = rx.recv().await {
                    let command: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    let error = format!("{NOT_RUN}: {refusal}");
                    let refused = json!({"id": command["id"], "error": error, "effect": "none"});
                    super::test_page_message(&bridge, refused).await;
                }
            };
            let result = tokio::select! {
                result = bridge.execute_js_for_window_typed("document.title", 300, "main") => result,
                () = refuse => unreachable!("the bridge keeps the channel open"),
            };
            match result {
                Err(BridgeError::NotDispatched { reason, .. }) => {
                    let expected = format!("{refusal}: the page was {was} until the deadline");
                    assert!(reason.starts_with(&expected), "{reason}")
                }
                other => panic!("expected not dispatched, got {other:?}"),
            }
        }
    }

    /// 0.17.6 live retest: an unfocused window whose page stops answering
    /// right after a script reloaded it is navigating, not hidden, so the
    /// refusal is the retryable page_navigating.
    #[tokio::test]
    async fn an_unanswered_probe_right_after_a_reload_is_page_navigating() {
        let (bridge, mut rx) = queued_bridge().await;
        bridge.force_background(Some(true));
        let sent = |at: Instant| {
            bridge.with_record("main", |record| record.navigation_seen = Some(at));
        };
        sent(Instant::now());
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("document.title", 30_000, "main")
                .await
        });
        let probe: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(probe["script"], "/*__CONNECTOR_LIVENESS__*/1");
        match task.await.unwrap() {
            Err(BridgeError::NotDispatched { reason, .. }) => {
                assert!(reason.starts_with("page_navigating"), "{reason}")
            }
            other => panic!("expected page_navigating, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "the script itself was never sent");
        // Long after the reload the same silence means a hidden window.
        sent(Instant::now() - Duration::from_millis(NAV_REQUEST_WINDOW_MS + 1));
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("document.title", 30_000, "main")
                .await
        });
        let _probe = rx.recv().await.unwrap();
        match task.await.unwrap() {
            Err(BridgeError::NotDispatched { reason, .. }) => {
                assert!(
                    reason.starts_with("window_not_visible") && reason.contains("--bring-to-front"),
                    "{reason}"
                )
            }
            other => panic!("expected window_not_visible, got {other:?}"),
        }
    }

    /// R2 0.17.7: a snapshot right after the window was hidden sometimes
    /// ran (the page still answered the probe) and sometimes timed out. A
    /// natively hidden window now refuses the read at once, every time,
    /// without sending anything.
    #[tokio::test]
    async fn screen_locked_refuses_eval_before_any_liveness_probe() {
        let (bridge, mut rx) = queued_bridge().await;
        bridge.force_background(Some(true));
        connector_client::screen::force_screen_locked(Some(Some(true)));
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            bridge.execute_js_for_window_typed("mutate()", 30_000, "main"),
        )
        .await;
        connector_client::screen::force_screen_locked(None);
        match result.expect("locked eval must fail promptly") {
            Err(BridgeError::NotDispatched { reason, .. }) => {
                assert!(reason.starts_with("screen_locked:"), "{reason}");
                assert!(!reason.contains("--bring-to-front"), "{reason}");
            }
            other => panic!("expected screen_locked, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "nothing should reach the page");
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_hidden_window_refuses_a_snapshot_every_time() {
        let (bridge, mut rx) = queued_bridge().await;
        bridge.force_hidden(Some(true));
        for attempt in 0..5 {
            match bridge.refuse_if_hidden("main", "snap").await {
                Err(BridgeError::NotDispatched { reason, .. }) => assert!(
                    reason.starts_with("window_not_visible") && reason.contains("windows focus"),
                    "attempt {attempt}: {reason}"
                ),
                other => panic!("attempt {attempt}: expected window_not_visible, got {other:?}"),
            }
        }
        assert!(rx.try_recv().is_err(), "nothing was sent to the page");
        bridge.force_hidden(Some(false));
        assert!(bridge.refuse_if_hidden("main", "snap").await.is_ok());
    }

    /// git-strata: a command to a suspended page in a background window is
    /// refused fast as window_not_visible, never sent (so never
    /// quarantined); a live background page runs it normally.
    #[tokio::test]
    async fn background_windows_are_probed_before_a_command_is_sent() {
        // With a strict CSP the page answers without compiling the text.
        let page = include_str!("bridge/page.js");
        assert!(page.contains(&format!("'{LIVENESS_PROBE}'")));
        for eval_blocked in [false, true] {
            let (bridge, mut rx) = queued_bridge().await;
            bridge
                .clients
                .lock()
                .await
                .get_mut("main")
                .unwrap()
                .eval_blocked = eval_blocked;
            let (native_tx, mut native) = mpsc::unbounded_channel();
            *bridge.test.native_sink.lock().unwrap() = Some(native_tx);
            bridge.force_background(Some(true));
            let started = Instant::now();
            // Suspended page: no reply.
            match bridge
                .execute_js_for_window_typed("mutate()", 30_000, "main")
                .await
            {
                Err(BridgeError::NotDispatched { reason, .. }) => {
                    assert!(reason.starts_with("window_not_visible"), "{reason}")
                }
                other => panic!("expected window_not_visible, got {other:?}"),
            }
            assert!(started.elapsed() < Duration::from_secs(5), "fails fast");
            let probe: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(probe["script"], LIVENESS_PROBE);
            let sent = rx.try_recv().or(native.try_recv());
            assert!(sent.is_err(), "the script itself was never sent");
            assert!(bridge.pending.lock().unwrap().is_empty());

            let worker = bridge.clone();
            let task = tokio::spawn(async move {
                worker
                    .execute_js_for_window_with_request_id("document.title", 5_000, "main", "title")
                    .await
            });
            let probe: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            super::test_page_message(&bridge, json!({"id": probe["id"], "result": 1})).await;
            let sent = if eval_blocked { &mut native } else { &mut rx };
            let command = sent.recv().await.unwrap();
            assert!(command.contains("document.title"), "{command}");
            super::test_page_message(&bridge, json!({"id": "title", "result": "t"})).await;
            assert_eq!(task.await.unwrap().unwrap(), json!("t"));
        }
    }

    /// Messages logged at document start, before the bridge exists (e.g.
    /// "[HMR] connected" after a reload), reach the log buffer exactly once.
    #[test]
    fn console_messages_from_document_start_survive_until_the_bridge_loads() {
        let Ok(probe) = std::process::Command::new("node").arg("--version").output() else {
            eprintln!("node unavailable; skipping");
            return;
        };
        assert!(probe.status.success());
        let directory = std::env::temp_dir().join(format!("bridge-early-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let early = directory.join("early.js");
        let init = directory.join("init.js");
        let runner = directory.join("probe.cjs");
        std::fs::write(&early, early_init_script()).unwrap();
        std::fs::write(&init, bridge_init_script(9555, "main")).unwrap();
        std::fs::write(&runner, PROBE).unwrap();
        let output = std::process::Command::new("node")
            .arg(&runner)
            .arg(&early)
            .arg(&init)
            .output()
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            result,
            json!({"messages": ["[HMR] connected", "{\"a\":1}", "after bridge"], "levels": ["log", "warn", "log"], "unloading": true, "earlyStopped": true})
        );
        const PROBE: &str = r#"const fs = require('fs');
const early = fs.readFileSync(process.argv[2], 'utf8');
const src = fs.readFileSync(process.argv[3], 'utf8');
const any = () => new Proxy(function () {}, { get: (t, k) => k === Symbol.toPrimitive ? () => '' : k === 'then' ? undefined : any(), apply: () => any(), construct: () => any() });
const listeners = {};
const ctx = { console: { log() {}, warn() {}, error() {}, info() {}, debug() {} }, setTimeout() { return 0; }, clearTimeout() {}, setInterval() { return 0; }, clearInterval() {},
  MutationObserver: class { observe() {} }, addEventListener(type, fn) { (listeners[type] = listeners[type] || []).push(fn); }, removeEventListener() {},
  __TAURI_INTERNALS__: { invoke() { return Promise.resolve(); } } };
ctx.window = ctx; ctx.top = ctx; ctx.self = ctx;
const scope = new Proxy(ctx, {
  has: () => true,
  get: (t, k) => k === Symbol.unscopables ? undefined : k in t ? t[k] : k in globalThis ? globalThis[k] : any(),
});
new Function('scope', 'with (scope) {' + early + '}')(scope);
ctx.console.log('[HMR] connected');
ctx.console.warn({ a: 1 });
new Function('scope', 'with (scope) {' + src + '}')(scope);
ctx.console.log('after bridge');
const logs = ctx.__CONNECTOR_TAKE_LOGS__();
(listeners.beforeunload || []).forEach(fn => fn({}));
const state = ctx.__CONNECTOR_PAGE_STATE__;
process.stdout.write(JSON.stringify({ messages: logs.map(e => e.message), levels: logs.map(e => e.level), unloading: state.unloadingAt > 0, earlyStopped: state.logs === null }));
"#;
    }

    #[tokio::test]
    async fn page_effect_report_reaches_execution_failure() {
        use connector_client::outcome::EffectStatus;
        for (report, expected) in [
            (Some("none"), EffectStatus::None),
            (Some("possible"), EffectStatus::Possible),
            (Some("forged"), EffectStatus::Possible),
            (None, EffectStatus::Possible),
        ] {
            let (bridge, mut rx) = queued_bridge().await;
            let worker = bridge.clone();
            let task = tokio::spawn(async move {
                worker
                    .execute_js_for_window_typed("readThenThrow()", 1000, "main")
                    .await
            });
            let command: serde_json::Value =
                serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            let mut message = json!({"id": command["id"], "error": "page threw"});
            if let Some(report) = report {
                message["effect"] = json!(report);
            }
            super::test_page_message(&bridge, message).await;
            let Err(BridgeError::ExecutionFailed { effect, .. }) = task.await.unwrap() else {
                panic!("expected an execution failure");
            };
            assert_eq!(effect, expected, "{report:?}");
        }
    }

    /// The page is done with the script, so its caller must not wait out the
    /// deadline and be left with an unknown outcome.
    #[tokio::test]
    async fn a_reply_that_cannot_be_read_fails_its_request_at_once() {
        use connector_client::outcome::EffectStatus;
        let half_an_emoji = r#""cut \ud83d""#;
        for (rest, expected) in [
            (
                format!(r#""result":{half_an_emoji}"#),
                EffectStatus::Possible,
            ),
            (
                format!(r#""error":{half_an_emoji},"effect":"none""#),
                EffectStatus::None,
            ),
            (
                r#""error":["no name"],"effect":"none""#.into(),
                EffectStatus::None,
            ),
            (r#""error":["no name"]"#.into(), EffectStatus::Possible),
        ] {
            let (bridge, mut rx) = queued_bridge().await;
            let worker = bridge.clone();
            let task = tokio::spawn(async move {
                worker
                    .execute_js_for_window_typed("save()", 60_000, "main")
                    .await
            });
            let command: serde_json::Value =
                serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            let id = command["id"].as_str().unwrap();
            let reply = format!(r#"{{"id":"{id}",{rest}}}"#);
            let client = bridge.clients.lock().await["main"].clone();
            bridge
                .handle_message(&reply, &client.tx, &client.conn_id)
                .await;
            let result = tokio::time::timeout(Duration::from_secs(5), task).await;
            // The event channel gets the same text inside a JSON string.
            let event = super::event_reply(&json!(reply).to_string(), id).unwrap();
            for result in [
                result.expect("answered").unwrap(),
                super::page_result(event),
            ] {
                let Err(BridgeError::ExecutionFailed { error, effect, .. }) = result else {
                    panic!("{rest}: {result:?}");
                };
                assert!(error.contains("could not be read"), "{rest}: {error}");
                assert_eq!(effect, expected, "{rest}");
            }
        }
        assert!(super::event_reply(r#"{"id":"another"}"#, "this").is_none());
    }

    #[test]
    fn native_scripts_embed_identity_as_json_data() {
        let script = "({value: '\\u4f60', text: \"${globalThis.unintended++} ` \\\\ \\\"\"})";
        let id = "id'`\\\"\\n${unsafe}";
        let generated =
            test_native_scripts(&PageScript::trusted(script), id, Some("event")).join("\n");
        assert!(
            generated.contains(script),
            "trusted code is inlined as code"
        );
        assert!(generated.contains(&format!("var id={}", serde_json::to_string(id).unwrap())));
        assert!(
            !generated.contains("+`")
                && !generated.contains("AsyncFunction")
                && !generated.contains("new Function"),
            "native scripts must not compile strings or use template literals"
        );
        let cases = json!([{"id": "t", "strings": false, "scripts": test_native_scripts(&PageScript::trusted(script), id, Some("event"))}]);
        let Some(out) = run_native_harness(&cases) else {
            return;
        };
        assert_eq!(out["t"]["id"], json!(id));
        assert_eq!(out["t"]["result"]["value"], json!("\u{4f60}"));
    }

    #[test]
    fn trusted_scripts_run_under_a_csp_that_blocks_eval() {
        let ok = PageScript::trusted("(async () => ({ n: 1 + 1 }))()");
        let bad = PageScript::trusted(")(");
        let throws = PageScript::trusted("(() => { throw new Error('boom') })()");
        let rejects = PageScript::trusted("Promise.reject({ message: ['no name'], status: 400 })");
        let revoked = PageScript::trusted(
            "(() => { const { proxy, revoke } = Proxy.revocable({}, {}); revoke(); throw proxy; })()",
        );
        let cut = PageScript::trusted(r"['\ud83d', '\ud83d\ude00', '\\ud83d']");
        let module = PageScript::trusted(
            "(() => { const m = Object.create(null); m.self = m; return m; })()",
        );
        let cases = json!([
            {"id": "ws-ok", "strings": false, "scripts": test_native_scripts(&ok, "a", None)},
            {"id": "ev-ok", "strings": false, "scripts": test_native_scripts(&ok, "b", Some("evt"))},
            {"id": "ws-bad", "strings": false, "scripts": test_native_scripts(&bad, "c", None)},
            {"id": "ev-bad", "strings": false, "scripts": test_native_scripts(&bad, "d", Some("evt"))},
            {"id": "throws", "strings": false, "scripts": test_native_scripts(&throws, "e", None)},
            {"id": "ev-throws", "strings": false, "scripts": test_native_scripts(&throws, "f", Some("evt"))},
            {"id": "ev-rejects", "strings": false, "scripts": test_native_scripts(&rejects, "g", Some("evt"))},
            {"id": "ev-revoked", "strings": false, "scripts": test_native_scripts(&revoked, "h", Some("evt"))},
            {"id": "ev-cut", "strings": false, "scripts": test_native_scripts(&cut, "i", Some("evt"))},
            {"id": "ev-module", "strings": false, "scripts": test_native_scripts(&module, "j", Some("evt"))},
        ]);
        let Some(out) = run_native_harness(&cases) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        assert_eq!(out["ws-ok"]["result"], json!({"n": 2}));
        assert_eq!(out["ev-ok"]["result"], json!({"n": 2}));
        assert_eq!(out["ev-ok"]["event"], json!("evt"));
        for case in ["ws-bad", "ev-bad"] {
            assert!(
                out[case]["error"]
                    .as_str()
                    .unwrap()
                    .contains(PAGE_SCRIPT_SYNTAX),
                "{case}: {}",
                out[case]
            );
            assert_eq!(out[case]["effect"], json!("none"));
        }
        assert_eq!(out["throws"]["error"], json!("boom"));
        assert_eq!(out["ev-throws"]["error"], json!("boom"));
        let error = out["ev-rejects"]["error"].as_str().expect("a text");
        assert_eq!(error, r#"{"message":["no name"],"status":400}"#);
        assert_eq!(out["ev-revoked"]["error"], json!("[unserializable]"));
        assert_eq!(
            out["ev-cut"]["result"],
            json!(["\u{fffd}", "\u{1f600}", r"\ud83d"])
        );
        // Neither JSON nor text; the caller used to wait for it in vain.
        let error = out["ev-module"]["error"].as_str();
        assert!(
            error.is_some_and(|text| text.contains("primitive")),
            "{out}"
        );
    }

    #[tokio::test]
    async fn eval_blocked_clients_receive_native_code_and_reply_over_the_socket() {
        let (bridge, mut rx) = queued_bridge().await;
        bridge
            .clients
            .lock()
            .await
            .get_mut("main")
            .unwrap()
            .eval_blocked = true;
        let (sink_tx, mut sink_rx) = mpsc::unbounded_channel();
        *bridge.test.native_sink.lock().unwrap() = Some(sink_tx);
        assert_eq!(bridge.eval_blocked("main").await, Some(true));
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_with_request_id("1 + 1", 1000, "main", "native-id")
                .await
        });
        let first = sink_rx.recv().await.unwrap();
        assert!(first.contains("__CONNECTOR_RUN__") && first.contains("1 + 1"));
        let done = sink_rx.recv().await.unwrap();
        assert!(done.contains(PAGE_SCRIPT_SYNTAX));
        assert!(rx.try_recv().is_err(), "no string command over the socket");
        super::test_page_message(&bridge, json!({"id": "native-id", "result": 2})).await;
        assert_eq!(task.await.unwrap().unwrap(), json!(2));
    }

    #[tokio::test]
    async fn no_bridge_client_and_a_silent_eval_channel_is_not_dispatched() {
        // R2 0.17.7: `get url` with 0 bridge clients used to end
        // outcome_unknown and quarantine backend + UI.
        let (bridge, _rx) = queued_bridge().await;
        bridge.clients.lock().await.clear();
        bridge.force_eval_probe(Some(false));
        let started = Instant::now();
        let error = bridge
            .execute_js_for_window_with_request_id("location.href", 400, "main", "no-client")
            .await
            .unwrap_err();
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "waits for a client"
        );
        match &error {
            BridgeError::NotDispatched { reason, .. } => {
                assert!(reason.starts_with("bridge_not_connected"), "{reason}")
            }
            other => panic!("expected not_dispatched, got {other:?}"),
        }
        assert!(!error.is_dispatched());
    }

    #[test]
    fn a_window_that_closed_has_its_own_code() {
        let now = Instant::now();
        let request = DispatchRequest {
            id: "waiting",
            asked: now,
            deadline: now,
            authorize: None,
        };
        let outcome = crate::handlers::bridge_error_outcome(request.window_closed("side"));
        let error = outcome.error.unwrap();
        assert_eq!(error.code, "window_not_ready");
        assert!(error.message.contains("'side' was closed"), "{error:?}");
    }

    #[tokio::test]
    async fn an_unconnected_page_is_refused_quickly_not_at_the_deadline() {
        // gfit 0.17.7: before any webview connected, a 30 s eval waited out
        // the whole deadline before failing.
        let (bridge, _rx) = queued_bridge().await;
        bridge.clients.lock().await.clear();
        bridge.force_eval_probe(Some(false));
        let started = Instant::now();
        let error = bridge
            .execute_js_for_window_with_request_id("1", 30_000, "main", "early")
            .await
            .unwrap_err();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(2500), "{waited:?}");
        assert!(waited < Duration::from_secs(6), "{waited:?}");
        match &error {
            BridgeError::NotDispatched { reason, .. } => {
                assert!(reason.starts_with("bridge_not_connected"), "{reason}");
                assert!(reason.contains("retry"), "{reason}");
            }
            other => panic!("expected not_dispatched, got {other:?}"),
        }
        let outcome = crate::handlers::bridge_error_outcome(error);
        let typed = outcome.error.unwrap();
        assert_eq!(typed.code, "bridge_not_connected");
        assert!(typed.retryable_before_dispatch);
        assert_eq!(
            outcome.effect,
            connector_client::outcome::EffectStatus::None
        );
    }

    #[tokio::test]
    async fn a_window_that_does_not_exist_yet_is_refused_at_once() {
        let (bridge, mut rx) = queued_bridge().await;
        bridge.force_window_missing(Some(true));
        let started = Instant::now();
        let error = bridge
            .execute_js_for_window_with_request_id("1", 30_000, "main", "no-window")
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(rx.try_recv().is_err(), "nothing sent");
        let outcome = crate::handlers::bridge_error_outcome(error);
        assert_eq!(
            outcome.execution,
            connector_client::outcome::ExecutionStatus::NotDispatched
        );
        let typed = outcome.error.unwrap();
        assert_eq!(typed.code, "window_not_ready");
        assert!(typed.retryable_before_dispatch);
    }

    #[tokio::test]
    async fn hello_records_eval_blocked_and_status_reports_it() {
        let (bridge, _rx) = queued_bridge().await;
        let key = crate::identity::bridge_key("main");
        super::test_page_message(
            &bridge,
            json!({"type": "hello", "id": "__bridge_hello__", "bridgeKey": key, "windowId": "main", "evalBlocked": true}),
        )
        .await;
        assert_eq!(bridge.eval_blocked("main").await, Some(true));
        let status = bridge.status().await;
        assert!(
            status.to_string().contains("\"evalBlocked\":true"),
            "{status}"
        );
    }
}

#[cfg(test)]
mod page_tests {
    use super::*;
    use crate::workflow::resources::for_client;
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use tokio::net::TcpStream;
    use tokio::sync::watch;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    /// A window of its own: the identity registry is shared by every test in
    /// the process, so only a unique label may navigate.
    fn unique_window() -> (String, String) {
        let label = uuid::Uuid::new_v4().to_string();
        let key = crate::identity::bridge_key(&label);
        (label, key)
    }

    /// Connect as a page of `label` holding `key`, over a real socket.
    async fn connect_page(
        bridge: &Bridge,
        label: &str,
        key: &str,
    ) -> WebSocketStream<MaybeTlsStream<TcpStream>> {
        let url = format!("ws://127.0.0.1:{}", bridge.port());
        let (mut page, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let hello = json!({"type": "hello", "windowId": label, "bridgeKey": key});
        page.send(Message::text(hello.to_string())).await.unwrap();
        while !bridge.bridge_connected(label).await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        page
    }

    /// Say hello as a page of `label` holding `key`; whether it was accepted.
    async fn hello(bridge: &Bridge, label: &str, key: &str) -> bool {
        let (tx, _rx) = mpsc::unbounded_channel();
        let hello = json!({"type": "hello", "windowId": label, "bridgeKey": key});
        bridge
            .handle_message(&hello.to_string(), &tx, "connection")
            .await
            .is_some()
    }

    /// The windows the page-ready hook was called for, in order.
    fn ready_pages(bridge: &Bridge) -> Arc<StdMutex<Vec<String>>> {
        let pages: Arc<StdMutex<Vec<String>>> = Arc::default();
        let seen = pages.clone();
        bridge.set_page_ready_hook(Arc::new(move |label| {
            seen.lock().unwrap().push(label.to_owned());
        }));
        pages
    }

    async fn next_command(rx: &mut mpsc::UnboundedReceiver<String>) -> serde_json::Value {
        let command = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        serde_json::from_str(&command.expect("a command arrives").unwrap()).unwrap()
    }

    /// Running out of file descriptors for a moment used to end the bridge
    /// for good, and no reloaded page could connect again.
    #[tokio::test]
    async fn a_failed_accept_is_retried_after_a_growing_delay() {
        let mut attempts = Vec::new();
        let served = accept_next(
            || {
                attempts.push(Instant::now());
                let result = match attempts.len() {
                    5 => Ok("connection"),
                    _ => Err(std::io::Error::other("Too many open files")),
                };
                async move { result }
            },
            "[test]",
        )
        .await;
        assert_eq!(served, "connection");
        assert_eq!(attempts.len(), 5);
        for (retry, pair) in attempts.windows(2).enumerate() {
            let waited = pair[1] - pair[0];
            assert!(
                waited >= ACCEPT_RETRY_MIN * (1 << retry),
                "retry {retry} came after {waited:?}"
            );
        }
    }

    /// A 16 MiB frame limit used to drop the connection, and with it every
    /// request the page was still working on.
    #[tokio::test]
    async fn a_large_reply_arrives_and_one_over_the_limit_fails_only_itself() {
        let bridge = Bridge::start().unwrap();
        let (label, key) = unique_window();
        let mut page = connect_page(&bridge, &label, &key).await;
        let ask = |script: &'static str| {
            let (bridge, label) = (bridge.clone(), label.clone());
            tokio::spawn(async move {
                bridge
                    .execute_js_for_window_typed(script, 60_000, &label)
                    .await
            })
        };
        let slow = ask("slow()");
        let slow_command = page.next().await.unwrap().unwrap();
        let slow_id: serde_json::Value =
            serde_json::from_str(slow_command.to_text().unwrap()).unwrap();

        for (size, arrives) in [(17 << 20, true), (MAX_REPLY_BYTES, false)] {
            let large = ask("large()");
            let command = page.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(command.to_text().unwrap()).unwrap();
            let reply = format!(
                r#"{{"id":{},"result":"{}"}}"#,
                command["id"],
                "a".repeat(size)
            );
            page.send(Message::text(reply)).await.unwrap();
            let result = large.await.unwrap();
            if arrives {
                assert_eq!(result.unwrap().as_str().unwrap().len(), size);
                continue;
            }
            let outcome = crate::handlers::bridge_error_outcome(result.unwrap_err());
            assert_eq!(outcome.error.unwrap().code, "response_too_large");
            assert_eq!(
                outcome.effect,
                connector_client::outcome::EffectStatus::Possible,
                "the script ran"
            );
        }

        let reply = json!({"id": slow_id["id"], "result": "still here"});
        page.send(Message::text(reply.to_string())).await.unwrap();
        assert_eq!(slow.await.unwrap().unwrap(), json!("still here"));
        crate::identity::window_destroyed(&label);
    }

    /// Before its page went, a script may have started something in the backend
    /// that still runs. So a closed page is not an answer.
    #[tokio::test]
    async fn a_page_that_closes_ends_its_requests_but_no_quarantine() {
        let dir = std::env::temp_dir().join(format!("connector-closed-{}", uuid::Uuid::new_v4()));
        let state = crate::state::PluginState::new(dir.clone()).unwrap();
        let bridge = Bridge::start().unwrap();
        let resources = state.workflow.resources.clone();
        let arbiter = resources.clone();
        bridge.set_late_settlement_hook(Arc::new(move |id, outcome| {
            arbiter.settle_late(id, outcome);
        }));
        let (label, key) = unique_window();
        let mut page = connect_page(&bridge, &label, &key).await;

        // The first caller has given up when the page closes, the second waits.
        let write = json!({"type": "execute_js", "script": "slowWrite()",
            "window_id": label, "timeout_ms": 100});
        let write = serde_json::from_value(write).unwrap();
        crate::server::handle_command("1".into(), write, &bridge, None, &state).await;
        assert_eq!(resources.quarantined(), 1);
        let (host, window) = (bridge.clone(), label.clone());
        let read = tokio::spawn(async move {
            host.execute_js_for_window_typed("slowRead()", 60_000, &window)
                .await
        });
        for script in ["slowWrite()", "slowRead()"] {
            let command = page.next().await.unwrap().unwrap();
            assert!(command.to_text().unwrap().contains(script), "{command}");
        }
        page.close(None).await.unwrap();

        let error = tokio::time::timeout(Duration::from_secs(5), read).await;
        let error = error.expect("it waits no longer").unwrap().unwrap_err();
        assert!(
            matches!(error, BridgeError::DispatchedOutcomeUnknown { .. }),
            "{error}"
        );
        let late = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let late = resources.list()["lateSettlements"][0]["outcome"].take();
                if !late.is_null() {
                    break late;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        assert_eq!(late.await.expect("the first request ends as well"), "lost");
        assert_eq!(resources.quarantined(), 1, "the quarantine is over");
        crate::identity::window_destroyed(&label);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One image that never loads delays `Finished` for as long as it hangs.
    #[tokio::test]
    async fn a_page_is_usable_at_its_handshake_not_when_its_last_image_loaded() {
        let bridge = Bridge::with_port(0);
        let ready = ready_pages(&bridge);
        let (label, previous_key) = unique_window();

        bridge.page_started(&label);
        assert!(crate::identity::page_loading(&label));
        assert!(!hello(&bridge, &label, &previous_key).await);
        bridge.page_ready(&label, &previous_key);
        assert!(
            crate::identity::page_loading(&label) && ready.lock().unwrap().is_empty(),
            "the replaced document must not answer for the new one"
        );

        let key = crate::identity::bridge_key(&label);
        assert!(hello(&bridge, &label, &key).await);
        assert!(!crate::identity::page_loading(&label));
        assert_eq!(*ready.lock().unwrap(), [label.as_str()]);

        // The page's own report and the late `Finished` add nothing.
        bridge.page_ready(&label, &key);
        assert!(!bridge.page_finished(&label));
        assert_eq!(ready.lock().unwrap().len(), 1);

        bridge.page_started(&label);
        assert!(crate::identity::page_loading(&label), "reloaded");
        crate::identity::window_destroyed(&label);
    }

    #[tokio::test]
    async fn a_page_without_a_bridge_socket_is_usable_once_it_reports_or_finishes() {
        let bridge = Bridge::with_port(0);
        let ready = ready_pages(&bridge);
        let (label, _) = unique_window();

        // Its CSP blocks the socket; it still reports a parsed DOM over IPC.
        bridge.page_started(&label);
        bridge.page_ready(&label, &crate::identity::bridge_key(&label));
        assert!(!crate::identity::page_loading(&label));
        assert_eq!(ready.lock().unwrap().len(), 1);

        // It says nothing at all, for example because the injection was lost.
        bridge.page_started(&label);
        assert!(bridge.page_finished(&label), "the caller injects again");
        assert!(!crate::identity::page_loading(&label));
        crate::identity::window_destroyed(&label);
    }

    /// An unfinished image keeps the webview "loading" after its document
    /// became usable, so that alone says nothing about leaving the page.
    #[test]
    fn a_page_with_a_hanging_image_is_leaving_only_if_a_new_document_was_requested() {
        let bridge = Bridge::with_port(0);
        let url = |path: &str| tauri::Url::parse(&format!("http://app.test/{path}")).unwrap();
        // What the window shows, what is requested, what it shows then, and
        // whether it is leaving if the page has the Navigation API, or not.
        for (shown, requested, then, leaving) in [
            ("page", None, "page", [false, false]),
            ("page", Some("next"), "next", [true, true]),
            ("page", Some("page"), "page", [true, true]),
            ("page", Some("frame"), "page", [false, false]),
            ("page", Some("page#/a"), "page#/a", [false, false]),
            ("page#/a", Some("page#/b"), "page#/b", [false, false]),
            ("page#/a", Some("page#/a"), "page#/a", [false, true]),
            ("page#/a", Some("page"), "page", [true, true]),
            ("page#/a", Some("next#/a"), "next#/a", [true, true]),
        ] {
            for (reports, leaving) in [true, false].into_iter().zip(leaving) {
                let case = format!("{shown}, {requested:?}, {then}, {reports}");
                let (label, _) = unique_window();
                bridge.page_started(&label);
                bridge.page_ready(&label, &crate::identity::bridge_key(&label));
                bridge.with_record(&label, |record| record.reports_navigation = reports);
                if let Some(requested) = requested {
                    bridge.navigation_requested(&label, &url(requested), Some(&url(shown)));
                }
                let replaced = |later: Duration| {
                    bridge.with_record(&label, |record| {
                        if let Some((_, at)) = &mut record.requested {
                            *at -= later;
                        }
                        record.is_replaced(Some(&url(then)))
                    })
                };
                assert_eq!(replaced(Duration::ZERO), leaving, "{case}");
                let later = Duration::from_millis(NAV_REQUEST_WINDOW_MS);
                assert!(!replaced(later), "{case}, long ago");
                bridge.page_finished(&label);
                assert!(replaced(later), "{case}, nothing else keeps it loading");
                crate::identity::window_destroyed(&label);
            }
        }
    }

    /// The bridge is injected when a document is committed: it waits for the
    /// parsed DOM, not for images, and then reports the page over IPC too.
    #[test]
    fn the_injected_bridge_starts_at_dom_content_loaded_and_reports_the_page() {
        const PROBE: &str = r#"const { init, pages } = JSON.parse(require('fs').readFileSync(0, 'utf8'));
const any = () => new Proxy(function () {}, { get: (t, k) => k === Symbol.toPrimitive ? () => '' : k === 'then' ? undefined : any(), apply: () => any(), construct: () => any() });
const run = ({ frame, hidden, readyState }) => {
  const parsed = [], timers = [], reports = [], attached = new Set();
  let layouts = 0;
  const createElement = () => ({ get offsetHeight() { layouts += attached.has(this); return 0; }, remove() { attached.delete(this); } });
  const page = { hidden, readyState: 'loading', createElement, body: { appendChild(el) { attached.add(el); return el; } },
    addEventListener(type, fn) { if (type === 'DOMContentLoaded') parsed.push(fn); } };
  const ctx = { console: { log() {}, warn() {}, error() {}, info() {}, debug() {} }, setTimeout(fn, ms) { timers.push([fn, ms]); return 0; }, clearTimeout() {}, setInterval() { return 0; }, clearInterval() {},
    requestAnimationFrame(fn) { if (frame) fn(); return 1; },
    document: new Proxy(page, { get: (t, k) => k in t ? t[k] : any() }),
    MutationObserver: class { observe() {} }, addEventListener() {}, removeEventListener() {},
    __TAURI_INTERNALS__: { invoke(cmd, args) { if (cmd === 'plugin:connector|page_ready') reports.push(args); return Promise.resolve(); } } };
  ctx.window = ctx; ctx.top = ctx; ctx.self = ctx;
  const scope = new Proxy(ctx, {
    has: () => true,
    get: (t, k) => k === Symbol.unscopables ? undefined : k in t ? t[k] : k in globalThis ? globalThis[k] : any(),
  });
  new Function('scope', 'with (scope) {' + init + '}')(scope);
  const whileParsing = ctx.__CONNECTOR_BRIDGE__ === true;
  page.readyState = readyState;
  parsed.forEach(fn => fn());
  const onceParsed = ctx.__CONNECTOR_BRIDGE__ === true;
  timers.forEach(([fn]) => fn());
  return { whileParsing, onceParsed, reports, layouts, left: attached.size };
};
process.stdout.write(JSON.stringify(pages.map(run)));
"#;
        // Only a visible page that still waits for its first frame needs the
        // connector to cause a layout.
        let cases = [
            (
                json!({"frame": false, "hidden": false, "readyState": "interactive"}),
                1,
            ),
            (
                json!({"frame": true, "hidden": false, "readyState": "interactive"}),
                0,
            ),
            (
                json!({"frame": false, "hidden": true, "readyState": "interactive"}),
                0,
            ),
            (
                json!({"frame": false, "hidden": false, "readyState": "complete"}),
                0,
            ),
        ];
        let pages: Vec<_> = cases.iter().map(|(page, _)| page).collect();
        let input = json!({"init": bridge_init_script(9555, "main"), "pages": pages});
        let Some(results) = run_in_node(PROBE, &input) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        let key = crate::identity::bridge_key("main");
        for ((page, layouts), result) in cases.iter().zip(results.as_array().unwrap()) {
            assert_eq!(
                *result,
                json!({"whileParsing": false, "onceParsed": true, "reports": [{"key": key}],
                    "layouts": layouts, "left": 0}),
                "{page}"
            );
        }
    }

    /// A hash router changes the URL without replacing the document, so the
    /// next command must run at once; a real navigation must still hold it.
    #[test]
    fn a_url_that_changed_inside_the_document_does_not_hold_up_commands() {
        // What a page at `#/list` was told or did before the next command,
        // and whether it runs that command.
        let cases = [
            (
                "(location.href = 'http://app.test/#/settings', 1)",
                json!({}),
                true,
            ),
            // Already there: the page only sees a navigation inside itself.
            (
                "(location.href = location.href, window.__CONNECTOR_PAGE_STATE__.navStayed++, 1)",
                json!({"navStayed": 0}),
                true,
            ),
            (
                "(() => { const location = {}; location.href = '/x'; return 1; })()",
                json!({}),
                true,
            ),
            ("(location.assign('/other'), 1)", json!({}), false),
            ("(location.reload(), 1)", json!({}), false),
            (
                "",
                json!({"navRequestedAgoMs": 10, "navRequestedFrom": "http://app.test/#/other"}),
                true,
            ),
            (
                "",
                json!({"navRequestedAgoMs": 10, "navRequestedFrom": "http://app.test/#/list"}),
                false,
            ),
            (
                "",
                json!({"navHintAgoMs": NAV_HINT_WINDOW_MS + 500, "navigationEvents": true}),
                true,
            ),
        ];
        let scripts = |script: &str| {
            test_native_scripts(&PageScript::trusted(script).gated(None), "id", Some("evt"))
        };
        let next = scripts("window.__CONNECTOR_PAGE_STATE__.lastCommandAt > 0");
        let pages: Vec<_> = cases
            .iter()
            .enumerate()
            .map(|(id, (script, state, _))| {
                let mut page = json!({"id": id, "strings": false, "scripts": next, "pageState": state,
                    "document": {"readyState": "complete"}, "location": {"href": "http://app.test/#/list"}});
                if !script.is_empty() {
                    page["scripts"] = json!(scripts(script));
                    page["then"] = json!(next);
                }
                page
            })
            .collect();
        let Some(out) = run_native_harness(&json!(pages)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for (id, (script, state, runs)) in cases.iter().enumerate() {
            let page = &out[id.to_string()];
            let next = page.get("then").unwrap_or(page);
            if *runs {
                assert_eq!(next["result"], json!(true), "{script} {state}: {page}");
            } else {
                let refusal = json!(format!("{NOT_RUN}: page_navigating"));
                assert_eq!(next["error"], refusal, "{script} {state}: {page}");
            }
        }
    }

    /// With a clock that the app has stopped, a script that only seemed to
    /// navigate used to hold up every later command.
    #[test]
    fn a_stopped_clock_does_not_keep_a_page_navigating() {
        let scripts = |script: &str| {
            test_native_scripts(&PageScript::trusted(script).gated(None), "id", Some("evt"))
        };
        let page = |id: &str, waited: u64| {
            let mut first = vec![
                "window.time = 5000; window.__CONNECTOR_BOOTSTRAP__ = { now: () => window.time }; Date.now = () => 1;"
                    .to_string(),
            ];
            first.extend(scripts("(location.assign('/other'), 1)"));
            let mut then = vec![format!("window.time += {waited};")];
            then.extend(scripts("window.__CONNECTOR_PAGE_STATE__.lastCommandAt"));
            json!({"id": id, "strings": false, "scripts": first, "then": then,
                "pageState": {"navigationEvents": true}, "location": {"href": "http://app.test/"}})
        };
        let pages = json!([
            page("soon", NAV_HINT_WINDOW_MS - 500),
            page("later", NAV_HINT_WINDOW_MS + 500),
        ]);
        let Some(out) = run_native_harness(&pages) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        let refusal = format!("{NOT_RUN}: page_navigating");
        assert_eq!(out["soon"]["then"]["error"], refusal, "{out}");
        // The bridge in the page compares this one with `Date.now()`.
        assert_eq!(out["later"]["then"]["result"], 1, "{out}");
    }

    /// Another app's page dialing this port, or a replaced document, used to
    /// leave a bare "not connected" and no trace of why.
    #[tokio::test]
    async fn refused_handshakes_are_reported_until_a_page_connects() {
        let (bridge, _rx) = super::test_queued_bridge().await;
        bridge.force_eval_probe(Some(false));
        let (label, key) = unique_window();
        assert!(!hello(&bridge, &label, "another-app").await);
        assert!(!hello(&bridge, &label, "another-app").await);

        let refused = bridge.status().await["refusedHandshakes"].clone();
        assert_eq!(refused[0]["windowId"], json!(label));
        assert_eq!(refused[0]["count"], 2);
        // Both the deadline and the shorter wait for a connection say so.
        for timeout_ms in [200, 30_000] {
            let error = bridge
                .execute_js_for_window_typed("1", timeout_ms, &label)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("bridge_not_connected")
                    && error.contains("refused for this window: 2"),
                "{error}"
            );
        }

        assert!(hello(&bridge, &label, &key).await);
        assert_eq!(bridge.status().await["refusedHandshakes"], json!([]));
        crate::identity::window_destroyed(&label);
    }

    #[tokio::test]
    async fn a_page_outside_the_injection_scope_is_refused_at_once() {
        let (bridge, _rx) = super::test_queued_bridge().await;
        bridge.clients.lock().await.clear();
        bridge.force_eval_probe(Some(false));
        *bridge.test.out_of_scope.lock().unwrap() = Some("https://login.test".into());
        let started = Instant::now();
        let error = bridge
            .execute_js_for_window_typed("1", 30_000, "main")
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        let typed = crate::handlers::bridge_error_outcome(error).error.unwrap();
        assert_eq!(typed.code, "origin_not_injected");
        assert!(!typed.retryable_before_dispatch, "waiting will not help");
        assert!(typed.message.contains("https://login.test"));
    }

    /// Run `script` on a page that answers everything; whether the page was
    /// probed first.
    async fn runs_probed(
        bridge: &Bridge,
        rx: &mut mpsc::UnboundedReceiver<String>,
        script: &'static str,
    ) -> bool {
        let worker = bridge.clone();
        let task = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed(script, 5_000, "main")
                .await
        });
        let mut probed = false;
        loop {
            let command = next_command(rx).await;
            // `<request>:<what is probed>`
            let probe = command["id"].as_str().unwrap().contains(':');
            super::test_page_message(bridge, json!({"id": command["id"], "result": 1})).await;
            if !probe {
                break;
            }
            probed = true;
        }
        task.await.unwrap().unwrap();
        probed
    }

    /// A page that navigates can go at any moment, and nobody knows what
    /// became of a script that it did not answer.
    #[tokio::test]
    async fn only_a_probe_is_lost_with_a_page_that_navigates() {
        let (bridge, _main) = super::test_queued_bridge().await;
        let (label, _) = unique_window();
        let (nowhere, _) = mpsc::unbounded_channel();
        let load = async |connection: &str| {
            bridge.page_started(&label);
            let (tx, rx) = mpsc::unbounded_channel();
            let key = crate::identity::bridge_key(&label);
            let hello = json!({"type": "hello", "windowId": label, "bridgeKey": key}).to_string();
            let hello = bridge.handle_message(&hello, &tx, connection);
            assert!(hello.await.is_some());
            rx
        };
        let answer =
            async |connection: &str, command: &serde_json::Value, mut reply: serde_json::Value| {
                reply["id"] = command["id"].clone();
                bridge
                    .handle_message(&reply.to_string(), &nowhere, connection)
                    .await;
            };
        let run = |script: &'static str| {
            let (bridge, label) = (bridge.clone(), label.clone());
            tokio::spawn(async move {
                bridge
                    .execute_js_for_window_typed(script, 5_000, &label)
                    .await
            })
        };
        let is_write =
            |command: &serde_json::Value| command["script"].as_str().unwrap().contains("write()");
        let refusal = json!({"error": format!("{NOT_RUN}: page_navigating"), "effect": "none"});
        let url: tauri::Url = "http://app.test/".parse().unwrap();
        // The script's text shows it, or only the page or the webview knows.
        for (leave, reply, requested) in [
            ("location.reload()", json!({"result": null}), false),
            (
                "link.click()",
                json!({"result": null, "navigating": true}),
                false,
            ),
            ("button.click()", json!({"result": null}), true),
        ] {
            let mut old = load("old").await;
            let left = run(leave);
            answer("old", &next_command(&mut old).await, reply).await;
            left.await.unwrap().unwrap();
            if requested {
                bridge.navigation_requested(&label, &url, Some(&url));
            }

            let write = run("write()");
            for refused in [true, false] {
                let probe = next_command(&mut old).await;
                assert!(!is_write(&probe), "{leave}: {probe}");
                if refused {
                    answer("old", &probe, refusal.clone()).await;
                }
            }
            reject_connection_pending(&bridge.pending, "old");
            assert!(bridge.disconnect_client(&label, "old").await);

            let mut new = load("new").await;
            let mut commands = Vec::new();
            while !commands.last().is_some_and(is_write) {
                commands.push(next_command(&mut new).await);
                answer("new", commands.last().unwrap(), json!({"result": "new"})).await;
            }
            assert_eq!(write.await.unwrap().unwrap(), "new", "{leave}");
            let again = run("1");
            let command = next_command(&mut new).await;
            answer("new", &command, json!({"result": 1})).await;
            again.await.unwrap().unwrap();
            assert!(new.try_recv().is_err(), "{leave}: this page stays");
        }
        crate::identity::window_destroyed(&label);
    }

    /// WebKit does not tell a page on a custom scheme that it will be reloaded,
    /// so its word alone is not enough where the host can see the load start.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_page_that_is_about_to_go_unawares_gets_only_a_probe() {
        let (bridge, mut page) = super::test_queued_bridge().await;
        bridge.force_background(Some(false));
        let url: tauri::Url = "tauri://localhost/".parse().unwrap();
        bridge.navigation_requested("main", &url, Some(&url));
        let worker = bridge.clone();
        let write = tokio::spawn(async move {
            worker
                .execute_js_for_window_typed("write()", 400, "main")
                .await
        });
        let probe = next_command(&mut page).await;
        bridge.test.leaving.store(true, Ordering::SeqCst);
        super::test_page_message(&bridge, json!({"id": probe["id"], "result": 1})).await;
        let error = write.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("page_navigating"), "{error}");
        assert!(page.try_recv().is_err(), "sent to a page that goes");
    }

    /// A click whose client cancelled it used to follow once the page, which
    /// was still loading, was ready.
    #[tokio::test]
    async fn a_refused_command_is_not_sent_again_once_its_client_is_gone() {
        let dir = std::env::temp_dir().join(format!("connector-gone-{}", uuid::Uuid::new_v4()));
        let state = crate::state::PluginState::new(dir.clone()).unwrap();
        let (bridge, mut page) = super::test_queued_bridge().await;
        let (client, gone) = watch::channel(());
        let click = json!({"type": "interact", "action": "click", "selector": "#go"});
        let click = serde_json::from_value(click).unwrap();
        let (host, leases) = (bridge.clone(), state.workflow.resources.clone());
        let click = tokio::spawn(for_client(gone, async move {
            crate::server::handle_command("1".into(), click, &host, None, &state).await
        }));

        let sent = next_command(&mut page).await;
        drop(client);
        let refusal = format!("{NOT_RUN}: page_loading");
        let refusal = json!({"id": sent["id"], "error": refusal, "effect": "none"});
        super::test_page_message(&bridge, refusal).await;

        let answer = tokio::time::timeout(Duration::from_secs(2), click).await;
        let answer = answer.expect("it waits no longer").unwrap();
        let outcome = answer.into_outcome("webview_interact");
        assert_eq!(
            outcome.execution,
            connector_client::outcome::ExecutionStatus::NotDispatched
        );
        assert_eq!(outcome.error.unwrap().code, "cancelled_before_dispatch");
        assert!(page.try_recv().is_err(), "sent again");
        let window = leases.try_acquire(vec!["ui/window/main".to_string()]);
        assert!(window.is_ok(), "the window is closed");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A client may send a command and disconnect at once, and an operation
    /// cleans up after its client has left. So only what is held up is given up.
    #[tokio::test]
    async fn a_command_that_is_held_up_is_given_up_once_its_client_is_gone() {
        // Asked first: whether a page in the background is alive, or whether
        // one that may navigate stays.
        let case = async |background: bool, navigates: bool| {
            let (bridge, mut page) = super::test_queued_bridge().await;
            bridge.force_background(Some(background));
            let answer = async |command: &serde_json::Value, mut reply: serde_json::Value| {
                reply["id"] = command["id"].clone();
                super::test_page_message(&bridge, reply).await;
            };
            let refusal = json!({"error": format!("{NOT_RUN}: page_loading"), "effect": "none"});
            for (delay, reply) in [
                (Duration::ZERO, json!({"result": "written"})),
                (Duration::ZERO, refusal),
                (HELD_UP, json!({"result": "too late"})),
            ] {
                bridge.with_record("main", |record| {
                    record.changed();
                    record.navigation_seen = navigates.then(Instant::now);
                });
                let (client, gone) = watch::channel(());
                let worker = bridge.clone();
                let write = tokio::spawn(for_client(gone, async move {
                    let run = worker.execute_js_for_window_typed("write()", 5_000, "main");
                    run.await.map_err(|error| error.to_string())
                }));
                let probe = next_command(&mut page).await;
                drop(client);
                tokio::time::sleep(delay).await;
                answer(&probe, json!({"result": 1})).await;
                if delay.is_zero() {
                    let command = next_command(&mut page).await;
                    assert!(command["script"].as_str().unwrap().contains("write()"));
                    answer(&command, reply.clone()).await;
                }
                match write.await.unwrap() {
                    Ok(result) => assert_eq!(result, "written"),
                    Err(error) => {
                        assert!(error.contains("cancelled_before_dispatch"), "{error}");
                        assert!(reply["result"] != "written", "nothing was in its way");
                    }
                }
                assert!(page.try_recv().is_err(), "sent although nobody waits");
            }
        };
        tokio::join!(case(true, false), case(false, true));
    }

    /// `resources` lists late answers, but nobody asked for a probe's.
    #[tokio::test]
    async fn a_probe_without_an_answer_is_not_a_late_request() {
        let (bridge, mut page) = super::test_queued_bridge().await;
        bridge.with_record("main", |record| {
            record.navigation_seen = Some(Instant::now());
        });
        let error = bridge
            .execute_js_for_window_typed("write()", 200, "main")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("page_navigating"), "{error}");
        let probe = next_command(&mut page).await;
        assert!(probe["id"].as_str().unwrap().ends_with(":stays"), "{probe}");
        assert_eq!(bridge.status().await["awaitingLateResult"], 0);
    }

    /// Every command used to cost visits to the main thread, and in a
    /// background window a round trip to the page as well.
    #[tokio::test]
    async fn a_page_that_just_answered_is_not_asked_again_until_something_changes() {
        let (bridge, mut rx) = super::test_queued_bridge().await;
        bridge.force_background(Some(true));
        let looks = || bridge.test.looks.load(Ordering::SeqCst);

        assert!(runs_probed(&bridge, &mut rx, "1").await, "nothing is known");
        let looked = looks();
        assert!(!runs_probed(&bridge, &mut rx, "1").await);
        assert_eq!(
            looks() > looked,
            cfg!(target_os = "macos"),
            "a page that cannot report a navigation is looked at where the host sees one"
        );

        let hello = json!({"type": "hello", "windowId": "main", "navigationEvents": true,
            "bridgeKey": crate::identity::bridge_key("main")});
        super::test_page_message(&bridge, hello).await;
        assert!(runs_probed(&bridge, &mut rx, "1").await, "new connection");
        let looked = looks();
        assert!(!runs_probed(&bridge, &mut rx, "1").await);
        assert_eq!(looks(), looked, "nothing was asked");
        bridge.with_record("main", |record| {
            record.in_view = Some(Instant::now() - RECENT_ANSWER);
        });
        assert!(!runs_probed(&bridge, &mut rx, "1").await);
        assert!(
            looks() > looked,
            "no event reports a window that got covered"
        );

        bridge.window_changed("main");
        assert!(runs_probed(&bridge, &mut rx, "1").await, "window event");
        let url = tauri::Url::parse("http://app.test/").unwrap();
        bridge.navigation_requested("main", &url, None);
        assert!(runs_probed(&bridge, &mut rx, "1").await, "navigation");
        bridge.with_record("main", |record| {
            record.answered = Some(Instant::now() - RECENT_ANSWER);
        });
        assert!(runs_probed(&bridge, &mut rx, "1").await, "old answer");
        assert!(!runs_probed(&bridge, &mut rx, "location.reload()").await);
        assert!(
            runs_probed(&bridge, &mut rx, "1").await,
            "a page asked to leave may answer and then go"
        );
        assert!(
            !runs_probed(&bridge, &mut rx, "1").await,
            "it answered, so it stayed"
        );
    }

    /// A command sent to a page that macOS suspends after its last answer
    /// waits out its deadline and leaves an unknown outcome.
    #[tokio::test]
    async fn a_page_out_of_view_is_probed_before_every_command() {
        let (bridge, mut rx) = super::test_queued_bridge().await;
        let hello = json!({"type": "hello", "windowId": "main", "navigationEvents": true,
            "bridgeKey": crate::identity::bridge_key("main")});
        super::test_page_message(&bridge, hello).await;
        for (focused, on_screen) in [(false, true), (true, true), (false, false)] {
            bridge.force_background(Some(!focused));
            bridge.force_hidden(Some(!on_screen));
            bridge.test.covered.store(on_screen, Ordering::SeqCst);
            for _ in 0..3 {
                assert!(
                    runs_probed(&bridge, &mut rx, "1").await,
                    "focused {focused}, on screen {on_screen}"
                );
            }
        }
        // Its CSP blocks the bridge socket, and the eval channel is silent.
        bridge.clients.lock().await.clear();
        bridge.force_eval_probe(Some(false));
        let run = bridge.execute_js_for_window_typed("1", 200, "main");
        let error = run.await.unwrap_err().to_string();
        assert!(error.contains("bridge_not_connected"), "{error}");
    }

    /// A command for `main` used to run in whatever page was connected, also
    /// while `main` itself was only reloading.
    #[tokio::test]
    async fn another_window_stands_in_for_main_only_if_there_is_no_main() {
        let bridge = Bridge::with_port(0);
        assert_eq!(bridge.window_instead_of_main(None).await, None);

        let (settings, _) = unique_window();
        let (bridge, mut rx) = super::test_queued_bridge_for(&settings).await;
        let instead = bridge.window_instead_of_main(None).await;
        assert_eq!(instead, Some(settings));

        // `main` is reloading.
        bridge.force_window_missing(Some(false));
        assert_eq!(bridge.window_instead_of_main(None).await, None);
        let read = bridge.execute_js_for_window_typed("1", 200, "main");
        let error = read.await.unwrap_err();
        assert!(
            matches!(error, BridgeError::NotDispatched { .. }),
            "{error}"
        );
        assert!(rx.try_recv().is_err(), "sent to another window");
        bridge.force_window_missing(None);

        let (second, key) = unique_window();
        assert!(hello(&bridge, &second, &key).await);
        let instead = bridge.window_instead_of_main(None).await;
        assert_eq!(instead, None, "which one?");
        assert!(bridge.disconnect_client(&second, "connection").await);
        assert!(hello(&bridge, "main", &crate::identity::bridge_key("main")).await);
        assert_eq!(bridge.window_instead_of_main(None).await, None);
    }

    /// The window changed while the page was answering: that answer says
    /// nothing about the window as it is now.
    #[tokio::test]
    async fn an_answer_from_before_a_window_event_proves_nothing() {
        let (bridge, mut rx) = super::test_queued_bridge().await;
        bridge.force_background(Some(false));
        let worker = bridge.clone();
        let task =
            tokio::spawn(
                async move { worker.execute_js_for_window_typed("1", 5_000, "main").await },
            );
        let command = next_command(&mut rx).await;
        bridge.window_changed("main");
        super::test_page_message(&bridge, json!({"id": command["id"], "result": 1})).await;
        task.await.unwrap().unwrap();
        assert!(!bridge.page_proof("main").alive);
    }

    /// Calls an app makes while it starts are only seen by a hook that is
    /// there before its scripts, and only the top document has a bridge.
    #[test]
    fn capture_is_installed_at_document_start_in_the_top_document_only() {
        const PROBE: &str = r#"const start = JSON.parse(require('fs').readFileSync(0, 'utf8'));
const any = () => new Proxy(function () {}, { get: (t, k) => k === Symbol.toPrimitive ? () => '' : k === 'then' ? undefined : any(), apply: () => any(), construct: () => any() });
const load = framed => {
  const ctx = { console: { log() {}, warn() {}, error() {}, info() {}, debug() {} }, setTimeout() { return 0; }, clearTimeout() {}, setInterval() { return 0; }, clearInterval() {},
    MutationObserver: class { observe() {} }, addEventListener() {}, removeEventListener() {},
    __TAURI_INTERNALS__: { invoke() { return Promise.resolve(); } } };
  ctx.window = ctx; ctx.self = ctx; ctx.top = framed ? {} : ctx;
  const scope = new Proxy(ctx, {
    has: () => true,
    get: (t, k) => k === Symbol.unscopables ? undefined : k in t ? t[k] : k in globalThis ? globalThis[k] : any(),
  });
  new Function('scope', 'with (scope) {' + start + '}')(scope);
  return [typeof ctx.__CONNECTOR_CAPTURE__, typeof ctx.__CONNECTOR_PAGE_STATE__];
};
process.stdout.write(JSON.stringify({ top: load(false), frame: load(true) }));
"#;
        let Some(out) = run_in_node(PROBE, &json!(crate::document_start_script())) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        assert_eq!(
            out,
            json!({"top": ["object", "object"], "frame": ["undefined", "undefined"]})
        );
    }
}
