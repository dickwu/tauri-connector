//! Application-owned leases: readers share a window, a writer holds it alone.
//! Unknown writes retain quarantine until explicit host resolution, a late
//! settlement, or [`QUARANTINE_TTL_MS`] expiry.

use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::watch;

/// Late settlements kept for diagnostics and for results that beat quarantine.
const LATE_HISTORY: usize = 32;

/// How long a request waits for a conflicting, unquarantined lease to be
/// released before it reports `resource_busy` (Inter: a screenshot and an
/// eval sent together). A quarantine is never waited on.
pub const LEASE_QUEUE_WAIT: std::time::Duration =
    std::time::Duration::from_millis(connector_client::LEASE_QUEUE_WAIT_MS);

/// How long an unknown-outcome quarantine isolates its resources before it
/// expires on its own (R2 0.17.7: every command answered `resource_busy`
/// until a manual step). Expiry is checked whenever a lease is requested and
/// whenever quarantines are listed, so `resources list` reports, and drops,
/// exactly the quarantines that already outlived the TTL, and nothing else.
pub const QUARANTINE_TTL_MS: u64 = connector_client::QUARANTINE_TTL_MS;

tokio::task_local! {
    /// Closes when the client that sent this task's request disconnects or
    /// cancels it.
    static CLIENT: watch::Receiver<()>;
}

/// Runs one client's request. If the client disconnects or cancels it, a lease
/// it still waits for is given up; whatever already runs is left to finish.
pub(crate) fn for_client<F: Future>(
    client: watch::Receiver<()>,
    request: F,
) -> impl Future<Output = F::Output> {
    // Boxed, because it is moved into a task: see `server::boxed`.
    CLIENT.scope(client, Box::pin(request))
}

/// Whether the client that sent this task's request disconnected or cancelled
/// it.
pub(crate) fn client_gone() -> bool {
    CLIENT.try_with(watch::Receiver::is_closed).unwrap_or(false)
}

/// What an operation needs while it runs. An `exclusive` resource admits
/// nobody else. A `shared` one admits other readers and passes through a
/// quarantine, so the app can be inspected after an unknown outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeaseRequest {
    pub exclusive: Vec<String>,
    pub shared: Vec<String>,
    /// Who asks, as `resource_busy` and `resources list` name it.
    pub holder: String,
}

impl LeaseRequest {
    pub fn exclusive<T: Into<String>>(resources: impl IntoIterator<Item = T>) -> Self {
        Self {
            exclusive: resources.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn shared<T: Into<String>>(resources: impl IntoIterator<Item = T>) -> Self {
        Self {
            shared: resources.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn held_by(mut self, holder: impl Into<String>) -> Self {
        self.holder = holder.into();
        self
    }

    pub fn is_empty(&self) -> bool {
        self.exclusive.is_empty() && self.shared.is_empty()
    }

    fn resources(&self) -> Vec<&String> {
        self.exclusive.iter().chain(&self.shared).collect()
    }

    fn blocked_by(&self, held: &Held) -> bool {
        overlap(&self.exclusive, &held.request.exclusive)
            || overlap(&self.exclusive, &held.request.shared)
            || held.quarantine.is_none() && overlap(&self.shared, &held.request.exclusive)
    }
}

impl From<Vec<String>> for LeaseRequest {
    fn from(resources: Vec<String>) -> Self {
        Self::exclusive(resources)
    }
}

#[derive(Clone, Default)]
pub struct ResourceArbiter {
    inner: Arc<Mutex<ArbiterState>>,
    /// Woken whenever a waiting request may be able to go on.
    released: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct ArbiterState {
    held: BTreeMap<String, Held>,
    /// Requests that wait, by number.
    waiting: BTreeMap<u64, Held>,
    /// How many requests came so far.
    came: u64,
    /// When an exclusive lease on each resource last ended.
    last_exclusive: BTreeMap<String, Instant>,
    /// Requests whose page result arrived after the caller stopped waiting.
    late: VecDeque<LateRecord>,
}

struct Held {
    request: LeaseRequest,
    /// Its place in the order in which all requests came.
    number: u64,
    since_ms: u64,
    quarantine: Option<Quarantine>,
}

struct Quarantine {
    reason: String,
    request_id: Option<String>,
    since_ms: u64,
}

struct LateRecord {
    request_id: String,
    outcome: LateOutcome,
    released: bool,
    at_ms: u64,
}

/// What the page reported for a request after its caller timed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LateOutcome {
    /// The script finished; its effects are known to have completed.
    Succeeded,
    /// The script failed and the page proved nothing effect-capable ran.
    FailedWithoutEffect,
    /// The script failed after effects may have started.
    Failed,
    /// No result arrived (connection closed or the late window expired).
    Lost,
    /// No settlement arrived before [`QUARANTINE_TTL_MS`]; the quarantine
    /// lifted itself.
    Expired,
}

impl LateOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::FailedWithoutEffect => "failed_without_effect",
            Self::Failed => "failed",
            Self::Lost => "lost",
            Self::Expired => "expired",
        }
    }

    /// Any answer ends the isolation, because the script no longer runs. A
    /// failure in time causes none either, even if it may have written.
    pub fn releases_quarantine(self) -> bool {
        !matches!(self, Self::Lost | Self::Expired)
    }
}

pub struct Lease {
    owner: String,
    arbiter: ResourceArbiter,
}

/// A place in the queue, given up when the request is served or stops waiting.
struct Turn {
    number: u64,
    arbiter: ResourceArbiter,
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.arbiter.lock().waiting.remove(&self.number);
        self.arbiter.released.notify_waiters();
    }
}

struct Busy {
    error: Value,
    quarantined: bool,
}

fn conflicts(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|s| s.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|s| s.starts_with('/'))
}

fn overlap(left: &[String], right: &[String]) -> bool {
    left.iter().any(|a| right.iter().any(|b| conflicts(a, b)))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn describe(id: &str, held: &Held) -> Option<Value> {
    let quarantine = held.quarantine.as_ref()?;
    let expires_at = quarantine.since_ms.saturating_add(QUARANTINE_TTL_MS);
    Some(json!({
        "id": id,
        "requestId": quarantine.request_id,
        "reason": quarantine.reason,
        "holder": held.holder(),
        "resources": held.request.resources(),
        "sinceMs": quarantine.since_ms,
        "expiresInMs": expires_at.saturating_sub(now_ms()),
    }))
}

impl Held {
    /// Whether this request waits for `held` to finish writing.
    fn waits_for_writer(&self, held: &Held) -> bool {
        self.request.blocked_by(held)
            && (held.quarantine.is_some() || !held.request.exclusive.is_empty())
    }

    fn holder(&self) -> &str {
        match self.request.holder.as_str() {
            "" => "unnamed operation",
            holder => holder,
        }
    }

    fn describe_active(&self) -> Value {
        let mut active = json!({
            "holder": self.holder(),
            "resources": self.request.resources(),
            "sinceMs": self.since_ms,
        });
        if self.request.exclusive.is_empty() {
            active["shared"] = json!(true);
        }
        active
    }
}

/// The `resource_busy` report. `queued` are requests that go first.
fn busy(blockers: &[(&String, &Held)], queued: &[&Held]) -> Busy {
    let quarantines: Vec<Value> = blockers
        .iter()
        .filter_map(|(id, held)| describe(id, held))
        .collect();
    let mut names = Vec::new();
    let mut holders = Vec::new();
    let active = blockers.iter().map(|(_, held)| (*held, false));
    for (held, waiting) in active.chain(queued.iter().map(|held| (*held, true))) {
        if held.quarantine.is_some() {
            continue;
        }
        let mut holder = held.describe_active();
        if waiting {
            holder["waiting"] = json!(true);
        }
        holders.push(holder);
        let resources: Vec<&str> = held
            .request
            .resources()
            .iter()
            .map(|r| r.as_str())
            .collect();
        names.push(format!(
            "{} ({}, {} {} s)",
            held.holder(),
            resources.join(" "),
            if waiting { "waiting for" } else { "for" },
            now_ms().saturating_sub(held.since_ms) / 1000
        ));
    }
    let quarantined = !quarantines.is_empty();
    let message = if quarantined {
        let ids: Vec<String> = quarantines
            .iter()
            .map(|q| {
                format!(
                    "{} ({})",
                    q["requestId"]
                        .as_str()
                        .unwrap_or_else(|| q["id"].as_str().unwrap_or("?")),
                    q["reason"].as_str().unwrap_or("unknown")
                )
            })
            .collect();
        let expires = quarantines
            .iter()
            .filter_map(|q| q["expiresInMs"].as_u64())
            .max()
            .unwrap_or_default();
        format!(
            "A previous operation with an unknown outcome quarantined this resource: {}. Check the app state, then run `tauri-connector resources release` (MCP: resources action=release) to lift it now; otherwise it expires on its own in {} s",
            ids.join(", "),
            expires.div_ceil(1000)
        )
    } else {
        let conflict = if blockers.is_empty() {
            "Another operation came first and waits for"
        } else {
            "A conflicting application operation holds"
        };
        format!("{conflict} this resource: {}", names.join(", "))
    };
    Busy {
        error: json!({
            "code": "resource_busy",
            "stage": "acquiring",
            "message": message,
            "quarantined": quarantined,
            "quarantines": quarantines,
            "holders": holders,
            "retryableBeforeDispatch": true
        }),
        quarantined,
    }
}

impl ArbiterState {
    /// The requests in line before `number` that go first if they conflict.
    /// One that waits for a writer from before it holds up nobody. A writer
    /// that came after it went past it, but that is no reason to let the next
    /// one pass too: a request for two resources would never get its turn while
    /// others keep using one of them each. A read passes as long as any writer
    /// is in the way.
    fn next_in_line(&self, number: u64, read: bool) -> Vec<&Held> {
        let mut next: Vec<&Held> = Vec::new();
        for (_, waiting) in self.waiting.range(..number) {
            let mut ahead = self.held.values().chain(next.iter().copied());
            if !ahead.any(|held| held.number < waiting.number && waiting.waits_for_writer(held)) {
                next.push(waiting);
            }
        }
        if read {
            next.retain(|waiting| {
                !self
                    .held
                    .values()
                    .any(|held| waiting.waits_for_writer(held))
            });
        }
        next
    }

    /// Every lease ends here, so [`ResourceArbiter::last_exclusive`] sees it.
    fn end(&mut self, id: &str) -> Option<Held> {
        let held = self.held.remove(id)?;
        for resource in &held.request.exclusive {
            self.last_exclusive.insert(resource.clone(), Instant::now());
        }
        Some(held)
    }

    /// Drops quarantines older than [`QUARANTINE_TTL_MS`] at `now` and
    /// records each one as an `expired` settlement. Returns how many lifted.
    fn expire_quarantines(&mut self, now: u64) -> usize {
        let expired: Vec<String> = self
            .held
            .iter()
            .filter(|(_, held)| {
                held.quarantine
                    .as_ref()
                    .is_some_and(|q| now.saturating_sub(q.since_ms) >= QUARANTINE_TTL_MS)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            if let Some(held) = self.end(id) {
                let request_id = held
                    .quarantine
                    .and_then(|q| q.request_id)
                    .unwrap_or_else(|| id.clone());
                self.record_late(&request_id, LateOutcome::Expired, true);
            }
        }
        expired.len()
    }

    /// One history entry per request: a repeat settlement for the same
    /// requestId (WebSocket and eval paths, or a retried watch) refreshes the
    /// existing entry instead of adding an identical line. A settled outcome
    /// is never downgraded to `lost`, and a released quarantine stays released.
    fn record_late(&mut self, request_id: &str, outcome: LateOutcome, released: bool) {
        if let Some(index) = self.late.iter().position(|r| r.request_id == request_id) {
            let mut record = self.late.remove(index).expect("index is in range");
            let rank = |o: LateOutcome| match o {
                LateOutcome::Lost | LateOutcome::Expired => 0,
                LateOutcome::Failed => 1,
                LateOutcome::Succeeded | LateOutcome::FailedWithoutEffect => 2,
            };
            if rank(outcome) >= rank(record.outcome) {
                record.outcome = outcome;
            }
            record.released |= released;
            record.at_ms = now_ms();
            self.late.push_back(record);
            return;
        }
        if self.late.len() >= LATE_HISTORY {
            self.late.pop_front();
        }
        self.late.push_back(LateRecord {
            request_id: request_id.to_string(),
            outcome,
            released,
            at_ms: now_ms(),
        });
    }
}

impl ResourceArbiter {
    fn lock(&self) -> std::sync::MutexGuard<'_, ArbiterState> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The arbiter state with expired quarantines already lifted.
    fn lock_current(&self) -> std::sync::MutexGuard<'_, ArbiterState> {
        let mut state = self.lock();
        if state.expire_quarantines(now_ms()) > 0 {
            self.released.notify_waiters();
        }
        state
    }

    pub fn try_acquire(&self, request: impl Into<LeaseRequest>) -> Result<Lease, Value> {
        let number = self.next_number();
        self.admit(&request.into(), number)
            .map_err(|busy| busy.error)
    }

    fn next_number(&self) -> u64 {
        let mut state = self.lock();
        state.came += 1;
        state.came
    }

    /// Requests that came earlier go first, so a stream of reads cannot starve
    /// a write.
    fn admit(&self, request: &LeaseRequest, number: u64) -> Result<Lease, Busy> {
        let owner = uuid::Uuid::new_v4().to_string();
        if !request.is_empty() {
            let mut state = self.lock_current();
            let blockers: Vec<(&String, &Held)> = state
                .held
                .iter()
                .filter(|(_, held)| request.blocked_by(held))
                .collect();
            let mut queued = state.next_in_line(number, request.exclusive.is_empty());
            queued.retain(|earlier| request.blocked_by(earlier));
            if !blockers.is_empty() || !queued.is_empty() {
                return Err(busy(&blockers, &queued));
            }
            state.held.insert(
                owner.clone(),
                Held {
                    request: request.clone(),
                    number,
                    since_ms: now_ms(),
                    quarantine: None,
                },
            );
        }
        Ok(Lease {
            owner,
            arbiter: self.clone(),
        })
    }

    fn wait_in_line(&self, request: &LeaseRequest, number: u64) -> Turn {
        self.lock().waiting.insert(
            number,
            Held {
                request: request.clone(),
                number,
                since_ms: now_ms(),
                quarantine: None,
            },
        );
        Turn {
            number,
            arbiter: self.clone(),
        }
    }

    /// Like [`Self::try_acquire`], but a conflict with an active
    /// (unquarantined) lease waits up to `wait` for it to be released. A
    /// quarantined conflict, or one still held at the end of the wait, is
    /// reported as before; nothing is dispatched while waiting.
    pub async fn acquire_within(
        &self,
        request: impl Into<LeaseRequest>,
        wait: std::time::Duration,
    ) -> Result<Lease, Value> {
        let request = request.into();
        let started = tokio::time::Instant::now();
        let deadline = started + wait;
        let mut client = CLIENT.try_with(Clone::clone).ok();
        let number = self.next_number();
        let mut turn = None;
        loop {
            let notified = self.released.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut busy = match self.admit(&request, number) {
                Ok(lease) => return Ok(lease),
                Err(busy) => busy,
            };
            let now = tokio::time::Instant::now();
            if busy.quarantined || now >= deadline {
                if !busy.quarantined && !wait.is_zero() {
                    let waited = now.duration_since(started).as_millis() as u64;
                    busy.error["waitedMs"] = json!(waited);
                    busy.error["message"] = json!(format!(
                        "{} (still held after waiting {waited} ms; retry when it finishes)",
                        busy.error["message"].as_str().unwrap_or_default()
                    ));
                }
                return Err(busy.error);
            }
            turn.get_or_insert_with(|| self.wait_in_line(&request, number));
            tokio::select! {
                _ = tokio::time::timeout_at(deadline, notified) => {}
                () = disconnected(&mut client) => {
                    return Err(json!({
                        "code": "cancelled_before_dispatch",
                        "stage": "acquiring",
                        "message": "The client disconnected or cancelled this request while it waited for the app; nothing ran",
                        "retryableBeforeDispatch": true
                    }));
                }
            }
        }
    }

    /// When an exclusive lease overlapping any of `resources` last ended; now
    /// while one is held. Tells whether a cached read may predate a write.
    pub fn last_exclusive(&self, resources: &[&str]) -> Option<Instant> {
        let state = self.lock_current();
        let touched = |resource: &String| resources.iter().any(|r| conflicts(resource, r));
        if state
            .held
            .values()
            .any(|held| held.request.exclusive.iter().any(touched))
        {
            return Some(Instant::now());
        }
        state
            .last_exclusive
            .iter()
            .filter(|(resource, _)| touched(resource))
            .map(|(_, ended)| *ended)
            .max()
    }

    pub fn quarantined(&self) -> usize {
        self.lock_current()
            .held
            .values()
            .filter(|h| h.quarantine.is_some())
            .count()
    }

    /// A quarantine without a request that could settle it.
    #[cfg(test)]
    pub(crate) fn restore_quarantine(&self, resources: Vec<String>) {
        self.lock().held.insert(
            uuid::Uuid::new_v4().to_string(),
            Held {
                request: LeaseRequest::from(resources).held_by("interrupted run"),
                number: 0,
                since_ms: now_ms(),
                quarantine: Some(Quarantine {
                    reason: "interrupted".into(),
                    request_id: None,
                    since_ms: now_ms(),
                }),
            },
        );
    }

    /// Active and quarantined leases plus recent late settlements, for
    /// `resources list`.
    pub fn list(&self) -> Value {
        let state = self.lock_current();
        let active: Vec<Value> = state
            .held
            .values()
            .filter(|held| held.quarantine.is_none())
            .map(Held::describe_active)
            .collect();
        let quarantined: Vec<Value> = state
            .held
            .iter()
            .filter_map(|(id, held)| describe(id, held))
            .collect();
        let late: Vec<Value> = state
            .late
            .iter()
            .rev()
            .map(|record| {
                json!({
                    "requestId": record.request_id,
                    "outcome": record.outcome.as_str(),
                    "releasedQuarantine": record.released,
                    "atMs": record.at_ms,
                })
            })
            .collect();
        json!({
            "active": active,
            "quarantined": quarantined,
            "lateSettlements": late,
            "quarantineTtlMs": QUARANTINE_TTL_MS,
        })
    }

    /// Explicit host resolution. `target` matches a requestId or quarantine id;
    /// `None` releases every quarantine. Active (unquarantined) leases are untouched.
    pub fn release(&self, target: Option<&str>) -> Vec<Value> {
        let mut state = self.lock();
        let ids: Vec<String> = state
            .held
            .iter()
            .filter(|(id, held)| {
                held.quarantine.as_ref().is_some_and(|q| match target {
                    None => true,
                    Some(target) => {
                        id.as_str() == target || q.request_id.as_deref() == Some(target)
                    }
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        let released: Vec<Value> = ids
            .iter()
            .filter_map(|id| {
                let held = state.end(id)?;
                describe(id, &held)
            })
            .collect();
        drop(state);
        self.released.notify_waiters();
        released
    }

    /// The page answered after the caller gave up, which lifts the matching
    /// quarantine, or its answer was lost, which is only recorded.
    pub fn settle_late(&self, request_id: &str, outcome: LateOutcome) -> bool {
        let mut state = self.lock();
        let matching: Vec<String> = state
            .held
            .iter()
            .filter(|(_, held)| {
                held.quarantine
                    .as_ref()
                    .is_some_and(|q| q.request_id.as_deref() == Some(request_id))
            })
            .map(|(id, _)| id.clone())
            .collect();
        let release = outcome.releases_quarantine() && !matching.is_empty();
        if release {
            for id in &matching {
                state.end(id);
            }
        }
        state.record_late(request_id, outcome, release);
        drop(state);
        if release {
            self.released.notify_waiters();
        }
        release
    }
}

/// Resolves when the client is gone; never for a request without a client.
async fn disconnected(client: &mut Option<watch::Receiver<()>>) {
    match client {
        Some(client) => while client.changed().await.is_ok() {},
        None => std::future::pending().await,
    }
}

impl ArbiterState {
    /// A late result can win the race against the caller applying quarantine.
    fn settled(&self, request_id: &str) -> bool {
        self.late
            .iter()
            .any(|r| r.request_id == request_id && r.outcome.releases_quarantine())
    }
}

impl Lease {
    #[cfg(test)]
    pub(crate) fn quarantine(&self, reason: &str) {
        self.quarantine_request(reason, None);
    }

    /// Quarantine keyed by the bridge requestId so a late settlement can lift it.
    pub fn quarantine_request(&self, reason: &str, request_id: Option<&str>) {
        let mut state = self.arbiter.lock();
        if let Some(request_id) = request_id
            && state.settled(request_id)
        {
            if let Some(record) = state
                .late
                .iter_mut()
                .rev()
                .find(|r| r.request_id == request_id)
            {
                record.released = true;
            }
            return;
        }
        if let Some(held) = state.held.get_mut(&self.owner)
            // A reader leaves nothing behind to isolate.
            && !held.request.exclusive.is_empty()
        {
            held.quarantine = Some(Quarantine {
                reason: reason.into(),
                request_id: request_id.map(str::to_string),
                since_ms: now_ms(),
            });
            drop(state);
            // Waiting readers may pass now, and waiting writers fail at once.
            self.arbiter.released.notify_waiters();
        }
    }

    /// Quarantine after a response whose outcome is unknown, keeping its requestId.
    pub fn quarantine_response(&self, reason: &str, response: &crate::protocol::Response) {
        let request_id = response
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.dispatch.get("requestId"))
            .and_then(Value::as_str);
        self.quarantine_request(reason, request_id);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.arbiter.lock();
        if state
            .held
            .get(&self.owner)
            .is_some_and(|h| h.quarantine.is_none())
        {
            state.end(&self.owner);
            drop(state);
            self.arbiter.released.notify_waiters();
        }
    }
}

/// How a tool uses the app while it runs.
#[derive(Clone, Copy)]
enum Access {
    /// Host state, the connector's own buffers, or a wait that must not hold
    /// up the action it waits for. Also tools that take their own leases.
    None,
    /// Page code that only reads the window.
    Read,
    /// Input, or anything else that changes the window.
    Write,
    /// App state behind commands and events.
    Backend,
    /// A script: a reader if `readOnly`, else it can reach the backend too.
    Script,
    /// A reader that may bring the window to the front first.
    Capture,
    /// Finds elements; writes only with an `action` other than `text`.
    Locator,
}

/// Trusted implementation metadata, never caller-provided metadata. A tool
/// missing here takes everything.
const TOOL_ACCESS: &[(&str, Access)] = &[
    ("webview_dom_snapshot", Access::Read),
    ("webview_find_element", Access::Read),
    ("webview_get_styles", Access::Read),
    ("webview_search_snapshot", Access::Read),
    ("debug_snapshot", Access::Read),
    ("webview_screenshot", Access::Capture),
    ("webview_execute_js", Access::Script),
    ("webview_interact", Access::Write),
    ("webview_keyboard", Access::Write),
    ("webview_act_and_verify", Access::Write),
    ("webview_locator", Access::Locator),
    ("ipc_monitor", Access::Write),
    ("ipc_execute_command", Access::Backend),
    ("ipc_emit_event", Access::Backend),
    ("window_resize", Access::Write),
    // The other window commands never run page code, so they stay available
    // while a window is quarantined: focus is the recovery step for a
    // background window that stopped answering.
    ("window_list", Access::None),
    ("window_info", Access::None),
    ("window_focus", Access::None),
    ("webview_wait_for", Access::None),
    ("webview_get_pointed_element", Access::None),
    ("get_cached_dom", Access::None),
    ("ipc_get_captured", Access::None),
    ("ipc_get_backend_state", Access::None),
    ("ipc_listen", Access::None),
    ("event_get_captured", Access::None),
    ("runtime_get_captured", Access::None),
    ("runtime_clear", Access::None),
    ("read_logs", Access::None),
    ("read_log_file", Access::None),
    ("clear_logs", Access::None),
    ("debug_mark", Access::None),
    ("artifact_list", Access::None),
    ("artifact_read", Access::None),
    ("artifact_compare", Access::None),
    ("artifact_prune", Access::None),
    ("bridge_status", Access::None),
    ("runtime_health", Access::None),
    ("app_identity", Access::None),
    ("list_devices", Access::None),
    ("get_setup_instructions", Access::None),
    ("resources", Access::None),
    ("ping", Access::None),
    ("batch_actions", Access::None),
    ("ipc_capture", Access::None),
    ("ipc_query", Access::None),
    ("webview_select_element", Access::None),
    ("workflow_run", Access::None),
    ("workflow_get", Access::None),
    ("workflow_cancel", Access::None),
    ("workflow_resume", Access::None),
    ("workflow_capabilities", Access::None),
];

/// The lease `name` needs for these arguments.
pub fn tool_resources(name: &str, args: &Value) -> LeaseRequest {
    let arg = |camel: &str, snake: &str| args.get(camel).or_else(|| args.get(snake));
    let window = format!(
        "ui/window/{}",
        arg("windowId", "window_id")
            .and_then(Value::as_str)
            .unwrap_or("main")
    );
    let is = |value: Option<&Value>| value.and_then(Value::as_bool) == Some(true);
    let action = args.get("action").and_then(Value::as_str);
    let access = TOOL_ACCESS.iter().find(|(tool, _)| *tool == name);
    let request = match access.map(|(_, access)| *access) {
        Some(Access::None) => LeaseRequest::default(),
        Some(Access::Read) => LeaseRequest::shared([window]),
        Some(Access::Write) => LeaseRequest::exclusive([window]),
        Some(Access::Backend) => LeaseRequest::exclusive(["backend"]),
        Some(Access::Script) if is(arg("readOnly", "read_only")) => LeaseRequest::shared([window]),
        Some(Access::Script) => LeaseRequest::exclusive(["backend".into(), window]),
        Some(Access::Capture) => {
            let mut request = LeaseRequest::shared([window]);
            if is(arg("bringToFront", "bring_to_front")) {
                request.exclusive.push("ui/global-focus".into());
            }
            request
        }
        Some(Access::Locator) if matches!(action, None | Some("text")) => LeaseRequest::default(),
        Some(Access::Locator) => LeaseRequest::exclusive([window]),
        None => LeaseRequest::exclusive(["backend", "ui"]),
    };
    request.held_by(name)
}

pub async fn acquire(
    state: &crate::state::PluginState,
    name: &str,
    args: &Value,
) -> Result<Lease, Value> {
    state
        .workflow
        .resources
        .acquire_within(tool_resources(name, args), LEASE_QUEUE_WAIT)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_conflicting_active_lease_is_waited_for_not_rejected() {
        // Inter: screenshot + eval sent together used to fail resource_busy.
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        let waiter = {
            let arbiter = arbiter.clone();
            tokio::spawn(async move {
                arbiter
                    .acquire_within(vec!["ui".into()], std::time::Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "the second request queues");
        drop(first);
        let lease = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("woken on release")
            .unwrap();
        assert!(lease.is_ok());
    }

    #[tokio::test]
    async fn the_queue_wait_is_bounded_and_never_waits_on_a_quarantine() {
        let arbiter = ResourceArbiter::default();
        let held = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        let busy = arbiter
            .acquire_within(vec!["ui".into()], std::time::Duration::from_millis(80))
            .await
            .err()
            .unwrap();
        assert_eq!(busy["code"], "resource_busy");
        assert_eq!(busy["retryableBeforeDispatch"], true);
        assert!(busy["waitedMs"].as_u64().unwrap() >= 70);
        held.quarantine("outcome_unknown");
        let started = std::time::Instant::now();
        let quarantined = arbiter
            .acquire_within(vec!["ui".into()], std::time::Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert_eq!(quarantined["quarantined"], true);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn native_window_reads_and_focus_skip_the_lease() {
        for name in ["window_list", "window_info", "window_focus"] {
            assert!(tool_resources(name, &json!({})).is_empty());
        }
    }

    /// The commands that `manage_window` turns into, and one without a tool.
    const WIRE_ONLY: [&str; 5] = [
        "ping",
        "window_focus",
        "window_info",
        "window_list",
        "window_resize",
    ];

    #[test]
    fn the_access_table_and_the_mcp_tool_list_agree() {
        let schema = crate::mcp_tool_schema::tool_definitions();
        let mut tools: Vec<&str> = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .filter(|tool| *tool != "manage_window")
            .chain(WIRE_ONLY)
            .collect();
        let mut table: Vec<&str> = TOOL_ACCESS.iter().map(|(name, _)| *name).collect();
        tools.sort_unstable();
        table.sort_unstable();
        assert_eq!(table, tools);
    }

    #[test]
    fn each_tool_takes_only_what_it_needs() {
        let window = || vec!["ui/window/w".to_string()];
        for (name, args) in [
            ("webview_dom_snapshot", json!({})),
            ("webview_find_element", json!({})),
            ("webview_get_styles", json!({})),
            ("webview_search_snapshot", json!({})),
            ("debug_snapshot", json!({})),
            ("webview_screenshot", json!({})),
            ("webview_execute_js", json!({"readOnly": true})),
            ("webview_execute_js", json!({"read_only": true})),
        ] {
            for key in ["windowId", "window_id"] {
                let mut args = args.clone();
                args[key] = json!("w");
                let expected = LeaseRequest::shared(window()).held_by(name);
                assert_eq!(tool_resources(name, &args), expected, "{name} {args}");
            }
        }
        for (name, args) in [
            ("webview_interact", json!({"action": "click"})),
            ("webview_keyboard", json!({})),
            ("webview_locator", json!({"action": "click"})),
            ("webview_act_and_verify", json!({})),
            ("window_resize", json!({})),
            ("ipc_monitor", json!({})),
        ] {
            let mut args = args.clone();
            args["windowId"] = json!("w");
            let expected = LeaseRequest::exclusive(window()).held_by(name);
            assert_eq!(tool_resources(name, &args), expected, "{name} {args}");
        }
        for name in ["ipc_execute_command", "ipc_emit_event"] {
            assert_eq!(tool_resources(name, &json!({})).exclusive, ["backend"]);
        }
        let script = tool_resources("webview_execute_js", &json!({}));
        assert_eq!(script.exclusive, ["backend", "ui/window/main"]);
        let raised = tool_resources("webview_screenshot", &json!({"bringToFront": true}));
        assert_eq!(raised.shared, ["ui/window/main"]);
        assert_eq!(raised.exclusive, ["ui/global-focus"]);
        for (name, args) in [
            ("webview_wait_for", json!({})),
            ("webview_locator", json!({})),
            ("webview_locator", json!({"action": "text"})),
            ("read_logs", json!({})),
            ("clear_logs", json!({})),
            ("debug_mark", json!({})),
            ("artifact_prune", json!({})),
            ("ipc_listen", json!({})),
            ("resources", json!({})),
        ] {
            assert!(tool_resources(name, &args).is_empty(), "{name} {args}");
        }
        assert_eq!(
            tool_resources("unknown", &json!({})).exclusive,
            ["backend", "ui"]
        );
    }

    #[test]
    fn parent_scope_conflicts_with_children_but_not_similar_prefixes() {
        assert!(conflicts("ui", "ui/window/main"));
        assert!(!conflicts("ui/window/main", "ui/window/main-two"));
        assert!(conflicts("backend", "backend/entity/task/123"));
    }

    #[test]
    fn leases_release_on_drop_and_cannot_reenter_with_caller_owner() {
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(vec!["ui/window/main".into()]).unwrap();
        assert!(arbiter.try_acquire(vec!["ui/window/main".into()]).is_err());
        drop(first);
        assert!(arbiter.try_acquire(vec!["ui/window/main".into()]).is_ok());
    }

    #[test]
    fn quarantine_survives_drop_without_blocking_diagnostics() {
        let arbiter = ResourceArbiter::default();
        let first = arbiter
            .try_acquire(vec!["ui".into(), "backend".into()])
            .unwrap();
        first.quarantine("outcome_unknown");
        drop(first);
        assert!(arbiter.try_acquire(vec!["ui/window/main".into()]).is_err());
        assert!(arbiter.try_acquire(Vec::new()).is_ok());
    }

    #[test]
    fn atomic_multi_resource_failure_does_not_leak_partial_lease() {
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(vec!["backend".into()]).unwrap();
        assert!(
            arbiter
                .try_acquire(vec!["ui".into(), "backend".into()])
                .is_err()
        );
        assert!(arbiter.try_acquire(vec!["ui".into()]).is_ok());
        drop(first);
    }

    fn reader() -> LeaseRequest {
        LeaseRequest::shared(["ui/window/main"]).held_by("webview_dom_snapshot")
    }

    fn writer() -> LeaseRequest {
        LeaseRequest::exclusive(["ui/window/main"]).held_by("webview_interact")
    }

    #[test]
    fn readers_share_and_pass_a_quarantine_but_writers_do_neither() {
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(reader()).unwrap();
        let second = arbiter.try_acquire(reader()).unwrap();
        assert!(arbiter.try_acquire(writer()).is_err());
        // Another window is not involved.
        assert!(
            arbiter
                .try_acquire(LeaseRequest::exclusive(["ui/window/other"]))
                .is_ok()
        );
        drop((first, second));
        let write = arbiter.try_acquire(writer()).unwrap();
        assert!(arbiter.try_acquire(reader()).is_err());
        write.quarantine_request("outcome_unknown", Some("req-1"));
        drop(write);
        assert!(arbiter.try_acquire(reader()).is_ok());
        assert_eq!(
            arbiter.try_acquire(writer()).err().unwrap()["quarantined"],
            true
        );
    }

    #[test]
    fn a_reader_never_leaves_a_quarantine() {
        let arbiter = ResourceArbiter::default();
        let read = arbiter.try_acquire(reader()).unwrap();
        read.quarantine_request("outcome_unknown", Some("req-1"));
        drop(read);
        assert_eq!(arbiter.quarantined(), 0);
        assert!(arbiter.try_acquire(writer()).is_ok());
    }

    #[tokio::test]
    async fn a_waiting_writer_goes_before_later_readers() {
        let wait = std::time::Duration::from_secs(5);
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(reader()).unwrap();
        let queue = |request: LeaseRequest| {
            let arbiter = arbiter.clone();
            tokio::spawn(async move { arbiter.acquire_within(request, wait).await })
        };
        let write = queue(writer());
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        // Readers would keep the window forever if each new one got in.
        let busy = arbiter.try_acquire(reader()).err().unwrap();
        assert_eq!(busy["holders"][0]["holder"], "webview_interact");
        assert_eq!(busy["holders"][0]["waiting"], true);
        let late = queue(reader());
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!write.is_finished() && !late.is_finished());
        drop(first);
        let write = write.await.unwrap().expect("its turn");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!late.is_finished(), "the writer holds the window now");
        drop(write);
        assert!(late.await.unwrap().is_ok());
    }

    /// Polls a request once, so that it is in line, and tells whether it waits.
    async fn waits<F: Future>(request: &mut std::pin::Pin<Box<F>>) -> bool {
        std::future::poll_fn(|cx| std::task::Poll::Ready(request.as_mut().poll(cx).is_pending()))
            .await
    }

    #[tokio::test]
    async fn a_lease_goes_to_whoever_waited_first() {
        let wait = std::time::Duration::from_secs(5);
        let arbiter = ResourceArbiter::default();
        for (earlier, later) in [
            (writer(), writer()),
            (reader(), writer()),
            (writer(), reader()),
        ] {
            let first = arbiter.try_acquire(writer()).unwrap();
            let mut earlier = Box::pin(arbiter.acquire_within(earlier, wait));
            assert!(waits(&mut earlier).await);
            let mut behind = Box::pin(arbiter.acquire_within(later.clone(), wait));
            assert!(waits(&mut behind).await);
            drop(first);
            // Nobody holds the window, but the first in line has yet to take it.
            assert!(waits(&mut behind).await);
            let busy = arbiter.try_acquire(later).err().unwrap();
            assert_eq!(busy["holders"][0]["waiting"], true, "{busy}");
            let message = busy["message"].as_str().unwrap();
            assert!(message.contains("came first"), "{message}");
            drop(earlier.await.expect("its turn"));
            assert!(behind.await.is_ok());
        }
    }

    /// Tokio runs the task it woke last first, so the arbiter has to keep order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writers_get_the_window_in_the_order_they_came() {
        let arbiter = ResourceArbiter::default();
        for _ in 0..100 {
            let first = arbiter.try_acquire(writer()).unwrap();
            let served = Arc::new(Mutex::new(Vec::new()));
            let mut line = tokio::task::JoinSet::new();
            for number in 0..3 {
                let (arbiter, served) = (arbiter.clone(), served.clone());
                let mut request = Box::pin(async move {
                    let wait = std::time::Duration::from_secs(5);
                    let lease = arbiter.acquire_within(writer(), wait).await.unwrap();
                    served.lock().unwrap().push(number);
                    drop(lease);
                });
                assert!(waits(&mut request).await);
                line.spawn(request);
            }
            line.spawn(async move { drop(first) });
            line.join_all().await;
            assert_eq!(*served.lock().unwrap(), [0, 1, 2]);
        }
    }

    /// A request that waits.
    fn in_line(arbiter: &ResourceArbiter, request: &LeaseRequest) -> Turn {
        arbiter.wait_in_line(request, arbiter.next_number())
    }

    #[test]
    fn a_request_for_two_resources_gets_its_turn_beside_clients_that_loop() {
        let arbiter = ResourceArbiter::default();
        let ipc = || arbiter.try_acquire(LeaseRequest::exclusive(["backend"]));
        let click = || arbiter.try_acquire(writer());
        let read = || arbiter.try_acquire(reader());
        let (first_ipc, first_click) = (ipc().unwrap(), click().unwrap());
        let both = LeaseRequest::exclusive(["backend", "ui/window/main"]);
        let script = in_line(&arbiter, &both);
        drop(first_ipc);
        let next_ipc = ipc().expect("the script waits for the first click anyway");
        drop(first_click);
        // If the next click went past the script too, the IPC call after it
        // could do the same, and so on.
        let busy = click().err().expect("the script came first");
        assert_eq!(busy["holders"][0]["resources"], json!(both.exclusive));
        assert_eq!(busy["holders"][0]["waiting"], true);
        let waiting_click = in_line(&arbiter, &writer());
        assert!(read().is_ok(), "neither of the two in line could go now");
        drop(next_ipc);
        assert!(ipc().is_err() && click().is_err() && read().is_err());
        drop((script, waiting_click));
        assert!(ipc().is_ok() && click().is_ok());
    }

    #[tokio::test]
    async fn a_request_that_still_waits_for_a_writer_holds_up_nobody_else() {
        let arbiter = ResourceArbiter::default();
        let everything = LeaseRequest::exclusive(["backend", "ui"]);
        let elsewhere = || arbiter.try_acquire(LeaseRequest::exclusive(["ui/window/other"]));

        let write = arbiter.try_acquire(writer()).unwrap();
        let run = in_line(&arbiter, &everything);
        assert!(elsewhere().is_ok());
        drop(write);
        assert!(elsewhere().is_err(), "it could go now");
        drop(run);

        // The writer in its way may be one that waits itself.
        let read = arbiter.try_acquire(reader()).unwrap();
        let write = in_line(&arbiter, &writer());
        let run = in_line(&arbiter, &everything);
        assert!(elsewhere().is_ok());
        drop(write);
        assert!(elsewhere().is_err(), "it waits for a reader alone");
        drop((read, run));
        assert!(elsewhere().is_ok());
    }

    #[tokio::test]
    async fn a_reader_that_stops_waiting_leaves_the_line() {
        let wait = std::time::Duration::from_secs(5);
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(writer()).unwrap();
        let (client, gone) = watch::channel(());
        let short = std::time::Duration::from_millis(20);
        let late = arbiter.acquire_within(reader(), short).await;
        assert_eq!(late.err().unwrap()["code"], "resource_busy");
        let mut left = Box::pin(for_client(gone, arbiter.acquire_within(reader(), wait)));
        assert!(waits(&mut left).await);
        drop(client);
        assert_eq!(
            left.await.err().unwrap()["code"],
            "cancelled_before_dispatch"
        );
        let mut dropped = Box::pin(arbiter.acquire_within(reader(), wait));
        assert!(waits(&mut dropped).await);
        let mut write = Box::pin(arbiter.acquire_within(writer(), wait));
        assert!(waits(&mut write).await);
        drop(first);
        assert!(waits(&mut write).await, "the last reader comes first");
        drop(dropped);
        let write = tokio::time::timeout(std::time::Duration::from_secs(2), write).await;
        assert!(write.expect("woken when the reader left").is_ok());
    }

    #[tokio::test]
    async fn a_writer_that_stops_waiting_lets_readers_through() {
        let arbiter = ResourceArbiter::default();
        let first = arbiter.try_acquire(reader()).unwrap();
        let write = {
            let arbiter = arbiter.clone();
            tokio::spawn(async move {
                arbiter
                    .acquire_within(writer(), std::time::Duration::from_secs(5))
                    .await
            })
        };
        let late = {
            let arbiter = arbiter.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                arbiter
                    .acquire_within(reader(), std::time::Duration::from_secs(5))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(!late.is_finished());
        write.abort();
        let late = tokio::time::timeout(std::time::Duration::from_secs(2), late).await;
        assert!(late.expect("woken when the writer left").unwrap().is_ok());
        drop(first);
    }

    #[tokio::test]
    async fn a_waiting_reader_passes_as_soon_as_the_writer_is_quarantined() {
        let arbiter = ResourceArbiter::default();
        let write = arbiter.try_acquire(writer()).unwrap();
        let read = {
            let arbiter = arbiter.clone();
            tokio::spawn(async move {
                arbiter
                    .acquire_within(reader(), std::time::Duration::from_secs(60))
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!read.is_finished());
        write.quarantine("outcome_unknown");
        let read = tokio::time::timeout(std::time::Duration::from_secs(2), read).await;
        assert!(read.expect("woken").unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_disconnected_client_gives_up_its_place_but_not_a_free_lease() {
        let arbiter = ResourceArbiter::default();
        let (client, gone) = watch::channel(());
        let wait = std::time::Duration::from_secs(60);
        let held = arbiter.try_acquire(writer()).unwrap();
        let waiting = {
            let arbiter = arbiter.clone();
            let request = async move { arbiter.acquire_within(writer(), wait).await };
            tokio::spawn(for_client(gone.clone(), request))
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiting.is_finished());
        drop(client);
        let dropped = tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await;
        let error = dropped.expect("dropped at once").unwrap().err().unwrap();
        assert_eq!(error["code"], "cancelled_before_dispatch");
        drop(held);
        // Sent and disconnected at once: nothing is in the way, so it runs.
        let free = for_client(gone, arbiter.acquire_within(writer(), wait)).await;
        assert!(free.is_ok());
    }

    #[tokio::test]
    async fn a_request_can_tell_that_its_client_is_gone() {
        assert!(!client_gone(), "this task serves no client");
        let (client, gone) = watch::channel(());
        assert!(!for_client(gone.clone(), async { client_gone() }).await);
        drop(client);
        assert!(for_client(gone, async { client_gone() }).await);
    }

    #[test]
    fn active_leases_are_listed_and_named_to_whoever_is_blocked() {
        let arbiter = ResourceArbiter::default();
        let write = arbiter
            .try_acquire(LeaseRequest::exclusive(["ui/window/main"]).held_by("picker"))
            .unwrap();
        let empty = arbiter
            .try_acquire(LeaseRequest::default().held_by("ping"))
            .unwrap();
        let listed = arbiter.list();
        assert_eq!(listed["active"].as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed["active"][0]["holder"], "picker");
        assert_eq!(listed["active"][0]["resources"], json!(["ui/window/main"]));
        assert!(listed["active"][0]["sinceMs"].as_u64().unwrap() > 0);
        assert!(listed["quarantined"].as_array().unwrap().is_empty());
        let busy = arbiter.try_acquire(reader()).err().unwrap();
        assert_eq!(busy["holders"], listed["active"]);
        assert_eq!(busy["quarantined"], false);
        let message = busy["message"].as_str().unwrap();
        assert!(
            message.contains("picker (ui/window/main, for "),
            "{message}"
        );
        write.quarantine("outcome_unknown");
        let listed = arbiter.list();
        assert!(listed["active"].as_array().unwrap().is_empty());
        assert_eq!(listed["quarantined"][0]["holder"], "picker");
        drop(empty);
    }

    #[test]
    fn the_last_exclusive_use_of_a_resource_is_remembered() {
        let arbiter = ResourceArbiter::default();
        let main = ["backend", "ui/window/main"];
        drop(arbiter.try_acquire(reader()).unwrap());
        drop(
            arbiter
                .try_acquire(LeaseRequest::exclusive(["ui/window/other"]))
                .unwrap(),
        );
        assert_eq!(arbiter.last_exclusive(&main), None);
        let before = Instant::now();
        let write = arbiter
            .try_acquire(LeaseRequest::exclusive(["ui"]))
            .unwrap();
        assert!(arbiter.last_exclusive(&main).unwrap() >= before);
        drop(write);
        let ended = arbiter.last_exclusive(&main).unwrap();
        assert!(ended >= before);
        assert_eq!(
            arbiter.last_exclusive(&main),
            Some(ended),
            "no longer moving"
        );
        arbiter
            .try_acquire(writer())
            .unwrap()
            .quarantine("outcome_unknown");
        assert!(arbiter.last_exclusive(&main).unwrap() > ended);
        arbiter.release(None);
        assert!(arbiter.last_exclusive(&main).unwrap() > ended);
    }

    #[test]
    fn resource_busy_names_the_quarantined_request_and_reason() {
        let arbiter = ResourceArbiter::default();
        let lease = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        lease.quarantine_request("outcome_unknown", Some("req-1"));
        drop(lease);
        let error = arbiter
            .try_acquire(vec!["ui/window/main".into()])
            .err()
            .unwrap();
        assert_eq!(error["code"], "resource_busy");
        assert_eq!(error["quarantined"], true);
        assert_eq!(error["quarantines"][0]["requestId"], "req-1");
        assert_eq!(error["quarantines"][0]["reason"], "outcome_unknown");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("req-1 (outcome_unknown)"), "{message}");
        assert!(message.contains("resources release"), "{message}");
    }

    #[test]
    fn explicit_release_lifts_one_or_all_quarantines() {
        let arbiter = ResourceArbiter::default();
        for (scope, id) in [("ui/window/a", "req-a"), ("ui/window/b", "req-b")] {
            let lease = arbiter.try_acquire(vec![scope.into()]).unwrap();
            lease.quarantine_request("outcome_unknown", Some(id));
        }
        arbiter.restore_quarantine(vec!["backend".into()]);
        let listed = arbiter.list();
        assert_eq!(listed["quarantined"].as_array().unwrap().len(), 3);
        let released = arbiter.release(Some("req-a"));
        assert_eq!(released.len(), 1);
        assert_eq!(released[0]["requestId"], "req-a");
        assert!(arbiter.try_acquire(vec!["ui/window/a".into()]).is_ok());
        assert!(arbiter.try_acquire(vec!["ui/window/b".into()]).is_err());
        assert!(arbiter.release(Some("missing")).is_empty());
        assert_eq!(arbiter.release(None).len(), 2);
        assert_eq!(arbiter.quarantined(), 0);
    }

    #[test]
    fn release_never_drops_an_active_lease() {
        let arbiter = ResourceArbiter::default();
        let active = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        assert!(arbiter.release(None).is_empty());
        assert!(arbiter.try_acquire(vec!["ui".into()]).is_err());
        drop(active);
    }

    #[test]
    fn a_late_failure_lifts_quarantine_and_is_recorded() {
        for (failure, name) in [
            (LateOutcome::FailedWithoutEffect, "failed_without_effect"),
            (LateOutcome::Failed, "failed"),
        ] {
            let arbiter = ResourceArbiter::default();
            let lease = arbiter.try_acquire(vec!["ui".into()]).unwrap();
            lease.quarantine_request("outcome_unknown", Some("req-late"));
            drop(lease);
            assert!(!arbiter.settle_late("other", LateOutcome::Succeeded));
            assert!(!arbiter.settle_late("req-late", LateOutcome::Lost));
            assert_eq!(arbiter.quarantined(), 1);
            assert!(arbiter.settle_late("req-late", failure));
            assert_eq!(arbiter.quarantined(), 0);
            let late = &arbiter.list()["lateSettlements"];
            assert_eq!(late[0]["requestId"], "req-late");
            assert_eq!(late[0]["outcome"], name);
            assert_eq!(late[0]["releasedQuarantine"], true);
            // The earlier `lost` settlement of the same request is folded into its line.
            assert_eq!(late[1]["requestId"], "other");
            assert_eq!(late.as_array().unwrap().len(), 2);
        }
    }

    #[test]
    fn repeated_late_settlements_for_one_request_keep_one_history_line() {
        let arbiter = ResourceArbiter::default();
        let lease = arbiter.try_acquire(vec!["window/main".into()]).unwrap();
        lease.quarantine_request("outcome_unknown", Some("req-dup"));
        assert!(arbiter.settle_late("req-dup", LateOutcome::Succeeded));
        assert!(!arbiter.settle_late("req-dup", LateOutcome::Succeeded));
        assert!(!arbiter.settle_late("req-dup", LateOutcome::Lost));
        assert!(!arbiter.settle_late("req-other", LateOutcome::Lost));
        let late = arbiter.list()["lateSettlements"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(late.len(), 2, "{late:?}");
        let dup = late.iter().find(|r| r["requestId"] == "req-dup").unwrap();
        assert_eq!(dup["outcome"], "succeeded");
        assert_eq!(dup["releasedQuarantine"], true);
    }

    #[test]
    fn late_success_lifts_quarantine_but_lost_results_keep_it() {
        let arbiter = ResourceArbiter::default();
        let lease = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        lease.quarantine_request("outcome_unknown", Some("req-1"));
        drop(lease);
        assert!(!arbiter.settle_late("req-1", LateOutcome::Lost));
        assert_eq!(arbiter.quarantined(), 1);
        assert!(arbiter.settle_late("req-1", LateOutcome::Succeeded));
        assert!(arbiter.try_acquire(vec!["ui".into()]).is_ok());
    }

    #[test]
    fn a_late_result_that_beats_quarantine_prevents_it() {
        for outcome in [LateOutcome::Succeeded, LateOutcome::Failed] {
            let arbiter = ResourceArbiter::default();
            let lease = arbiter.try_acquire(vec!["ui".into()]).unwrap();
            assert!(!arbiter.settle_late("req-race", outcome));
            lease.quarantine_request("outcome_unknown", Some("req-race"));
            drop(lease);
            assert_eq!(arbiter.quarantined(), 0);
            assert_eq!(
                arbiter.list()["lateSettlements"][0]["releasedQuarantine"],
                true
            );
        }
    }

    fn backdate(arbiter: &ResourceArbiter, by_ms: u64) {
        for held in arbiter.lock().held.values_mut() {
            if let Some(q) = held.quarantine.as_mut() {
                q.since_ms = q.since_ms.saturating_sub(by_ms);
            }
        }
    }

    #[test]
    fn a_stale_quarantine_expires_on_the_next_acquire() {
        // R2 0.17.7: every command said resource_busy until a manual step.
        let arbiter = ResourceArbiter::default();
        let lease = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        lease.quarantine_request("outcome_unknown", Some("req-old"));
        drop(lease);
        let busy = arbiter.try_acquire(vec!["ui".into()]).err().unwrap();
        assert_eq!(busy["quarantined"], true);
        let left = busy["quarantines"][0]["expiresInMs"].as_u64().unwrap();
        assert!(left > 0 && left <= QUARANTINE_TTL_MS, "{busy}");
        assert!(
            busy["message"]
                .as_str()
                .unwrap()
                .contains("expires on its own"),
            "{busy}"
        );
        backdate(&arbiter, QUARANTINE_TTL_MS);
        let lease = arbiter.try_acquire(vec!["ui".into()]).expect("expired");
        drop(lease);
        assert_eq!(arbiter.quarantined(), 0);
        let listed = arbiter.list();
        assert_eq!(listed["lateSettlements"][0]["requestId"], "req-old");
        assert_eq!(listed["lateSettlements"][0]["outcome"], "expired");
        assert_eq!(listed["lateSettlements"][0]["releasedQuarantine"], true);
        assert_eq!(listed["quarantineTtlMs"], QUARANTINE_TTL_MS);
    }

    #[test]
    fn listing_only_drops_quarantines_past_their_ttl() {
        let arbiter = ResourceArbiter::default();
        let fresh = arbiter.try_acquire(vec!["ui".into()]).unwrap();
        fresh.quarantine_request("outcome_unknown", Some("req-fresh"));
        drop(fresh);
        // A read-only listing never lifts a live quarantine.
        for _ in 0..3 {
            assert_eq!(arbiter.list()["quarantined"].as_array().unwrap().len(), 1);
        }
        assert_eq!(arbiter.quarantined(), 1);
        // Leave a second of slack: the real clock keeps moving between steps.
        backdate(&arbiter, QUARANTINE_TTL_MS - 1_000);
        assert_eq!(arbiter.list()["quarantined"].as_array().unwrap().len(), 1);
        backdate(&arbiter, 1_000);
        assert!(arbiter.list()["quarantined"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_expired_quarantine_does_not_hold_a_queued_request() {
        let arbiter = ResourceArbiter::default();
        let lease = arbiter.try_acquire(vec!["backend".into()]).unwrap();
        lease.quarantine("interrupted");
        drop(lease);
        backdate(&arbiter, QUARANTINE_TTL_MS);
        let lease = arbiter
            .acquire_within(vec!["backend".into()], std::time::Duration::ZERO)
            .await
            .expect("an expired quarantine is not a conflict");
        drop(lease);
    }
}
