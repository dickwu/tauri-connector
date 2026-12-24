use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use connector_client::outcome::{
    EffectStatus, ExecutionOutcome, ExecutionStatus, VerificationStatus, WorkflowError,
};
use connector_client::workflow::{WorkflowSpec, resolve_condition, resolve_step};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, Semaphore};

use super::{
    journal::{Journal, JournalRecord, Lookup},
    resources::{LeaseRequest, ResourceArbiter},
};
use crate::{
    bridge::Bridge,
    protocol::{Response, ResponsePayload},
    state::PluginState,
};

/// Runs kept in memory. The journal has the reports of older ones.
const MAX_RUNS: usize = 1000;
const MIN_TOKEN_BYTES: usize = 32;

/// Accept a workflow token only when it is long enough, and say so when a
/// configured token is ignored instead of silently running without one.
fn valid_token(token: Option<String>, source: &str) -> Option<String> {
    match token {
        Some(token) if token.len() >= MIN_TOKEN_BYTES => Some(token),
        Some(token) if !token.is_empty() => {
            eprintln!(
                "[connector] ignoring {source}: workflow tokens need at least {MIN_TOKEN_BYTES} bytes (got {}); workflows stay disabled and inspection runs unauthenticated",
                token.len()
            );
            None
        }
        _ => None,
    }
}
const MAX_LIVE_RUNS: usize = 20;
/// How long the page may still take to answer once a write's step ran out of
/// time. Its answer is worth more than an unknown outcome.
const ANSWER_GRACE: Duration = Duration::from_millis(500);
/// How much longer to wait for a backend that keeps no time of its own. The
/// bridge does, and only after its own timeout can a late answer still lift a
/// quarantine.
const BACKEND_MARGIN: Duration = Duration::from_secs(1);

type BackendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Value, Box<ExecutionOutcome>>> + Send + 'a>>;

trait Backend: Send + Sync {
    fn call<'a>(
        &'a self,
        window: &'a str,
        request: Value,
        timeout_ms: u64,
        request_id: String,
    ) -> BackendFuture<'a>;
}

struct AppBackend {
    bridge: Bridge,
    app: Option<tauri::AppHandle>,
    state: PluginState,
    principal: String,
}

impl AppBackend {
    fn authorized(&self) -> Result<(), Box<ExecutionOutcome>> {
        self.state
            .workflow
            .authorize(&json!({"authToken":self.principal}))
            .map(|_| ())
            .map_err(|_| refused("unauthorized", "Workflow authorization was revoked"))
    }
}

impl Backend for AppBackend {
    fn call<'a>(
        &'a self,
        window: &'a str,
        request: Value,
        timeout_ms: u64,
        request_id: String,
    ) -> BackendFuture<'a> {
        Box::pin(async move {
            self.authorized()?;
            if request["cmd"] == "tool" {
                let name = request["tool"].as_str().unwrap_or_default();
                // Neither takes a lease: the run holds one.
                let response = match name {
                    "bridge_status" => Response::success("mcp".into(), self.bridge.status().await),
                    "ipc_get_backend_state" => {
                        crate::handlers::backend_state("mcp", self.app.as_ref()).await
                    }
                    _ => {
                        return Err(refused(
                            "unauthorized",
                            "Tool is not in the host workflow allowlist",
                        ));
                    }
                };
                if let ResponsePayload::Success { result } = response.payload {
                    return Ok(json!({"ok":true,"dispatched":false,"data":result}));
                }
                return Err(Box::new(response.into_outcome(name)));
            }
            // Poll cadence belongs to the host condition loop. It is not a
            // page identity field and must not enter the runtime handshake.
            let mut request = request;
            if let Some(context) = request.get_mut("context").and_then(Value::as_object_mut) {
                context.remove("pollIntervalMs");
            }
            self.bridge
                .execute_runtime_authorized(
                    window,
                    "workflow",
                    request,
                    timeout_ms,
                    &request_id,
                    &|| self.authorized().is_ok(),
                )
                .await
                .map_err(|error| {
                    let outcome = Box::new(crate::handlers::bridge_error_outcome(error));
                    match self.authorized() {
                        // The bridge has no code for a credential it refused.
                        Err(revoked) if outcome.execution == ExecutionStatus::NotDispatched => {
                            revoked
                        }
                        _ => outcome,
                    }
                })
        })
    }
}

fn allowed_tool(name: &str) -> bool {
    matches!(name, "bridge_status" | "ipc_get_backend_state")
}

struct Run {
    /// `None` for a run read back from the journal, which can only be read.
    spec: Option<WorkflowSpec>,
    report: Value,
    outcomes: BTreeMap<String, ExecutionOutcome>,
    contexts: HashMap<String, Value>,
    index: usize,
    started: Instant,
    cancel: Arc<AtomicBool>,
    notify: Arc<Notify>,
    executing: bool,
    run_key_hash: String,
    spec_hash: String,
    principal_hash: String,
    secrets: Vec<String>,
    events: Vec<Value>,
    evidence: BTreeMap<String, Value>,
    /// Memory for the spec and `secrets`, which never change.
    spec_bytes: usize,
    reservation: super::budget::Reservation,
}

impl Run {
    fn finished(&self) -> bool {
        matches!(
            self.report["status"].as_str(),
            Some("completed" | "failed" | "cancelled")
        )
    }

    /// Whether the run has used up its deadline.
    fn expired(&self) -> bool {
        self.spec
            .as_ref()
            .is_none_or(|spec| self.started.elapsed() >= Duration::from_millis(spec.deadline_ms))
    }

    /// Whether `continue` may send the blocked step, or why not.
    fn can_continue(&self) -> Result<(), &'static str> {
        let blocked = &self.report["blockedOutcome"];
        if self.cancel.load(Ordering::SeqCst)
            || self.report["status"] != "paused"
            || blocked["execution"] != "not_dispatched"
        {
            return Err("Only undispatched paused steps can continue");
        }
        if self.expired() {
            return Err("Original run deadline has expired");
        }
        // A run stays bound to the page its earlier steps saw in a window.
        let page_replaced = matches!(
            blocked["error"]["code"].as_str(),
            Some("target_changed" | "stale_ref" | "semantic_version_changed")
        );
        if page_replaced
            && let Some(spec) = &self.spec
            && let Some(step) = spec.steps.get(self.index)
            && self
                .contexts
                .contains_key(step.window_id.as_ref().unwrap_or(&spec.window_id))
        {
            return Err("The page this run started on is gone; use a new runKey for the new page");
        }
        Ok(())
    }

    /// Whether `reconcile` can check the blocked step again, or why not.
    fn can_reconcile(&self) -> Result<(), &'static str> {
        let step = self
            .spec
            .as_ref()
            .and_then(|spec| spec.steps.get(self.index))
            .ok_or("No blocked step to reconcile")?;
        if step.expect.is_none() {
            return Err("No read-only postcondition is available; inspect diagnostics");
        }
        Ok(())
    }

    /// What a caller may ask for next. `workflow_resume` makes the same checks,
    /// so whoever follows this list is not refused.
    fn allowed_actions(&self) -> Vec<&'static str> {
        let mut actions = vec!["get"];
        if self.spec.is_none() {
            return actions;
        }
        if !self.executing {
            let sent = self.report["blockedOutcome"]["execution"]
                .as_str()
                .is_some_and(|execution| execution != "not_dispatched");
            if self.can_continue().is_ok() {
                actions.push("continue");
            }
            if sent && self.can_reconcile().is_ok() {
                actions.push("reconcile");
            }
        }
        if (self.executing || self.report["status"] == "paused")
            && !self.cancel.load(Ordering::SeqCst)
        {
            actions.push("cancel");
        }
        actions
    }

    /// What this run takes in memory, as far as its JSON tells.
    fn retained_bytes(&self) -> usize {
        let results = self
            .outcomes
            .values()
            .map(|outcome| estimated_bytes(&outcome.data).saturating_add(1024));
        [&self.report]
            .into_iter()
            .chain(self.contexts.values())
            .chain(&self.events)
            .chain(self.evidence.values())
            .map(estimated_bytes)
            .chain(results)
            .fold(
                std::mem::size_of::<Self>().saturating_add(self.spec_bytes),
                usize::saturating_add,
            )
    }

    /// Keeps, and charges, only what can still be asked for.
    fn settle(&mut self) {
        // The contexts stay: they tell that a run cannot go on on another page.
        if self.can_continue().is_err() && self.can_reconcile().is_err() {
            self.outcomes.clear();
        }
        let bytes = self.retained_bytes();
        // Only the last few events can make a run larger here.
        let _ = self.reservation.resize(bytes);
    }
}

#[derive(Default)]
struct Registry {
    by_key: HashMap<String, String>,
    runs: HashMap<String, Arc<Mutex<Run>>>,
}

impl Registry {
    /// Forgets the oldest run that has ended, or else the oldest that ran out
    /// of time while paused. Its report stays in the journal. Returns whether
    /// there was one.
    fn evict(&mut self) -> bool {
        let oldest = self
            .runs
            .iter()
            .filter_map(|(run_id, run)| {
                // Whoever holds the lock still needs the run.
                let entry = run.try_lock().ok()?;
                let ended = !entry.executing && (entry.finished() || entry.expired());
                // Memory has the only copy of a state that could not be written.
                (ended && entry.report.get("persistenceWarning").is_none()).then(|| {
                    let key = entry.run_key_hash.clone();
                    (!entry.finished(), entry.started, run_id.clone(), key)
                })
            })
            .min();
        let Some((_, _, run_id, key)) = oldest else {
            return false;
        };
        self.by_key.remove(&key);
        self.runs.remove(&run_id);
        true
    }
}

pub struct WorkflowService {
    pub resources: ResourceArbiter,
    directory: PathBuf,
    token: std::sync::Mutex<Option<String>>,
    authorization_generation: AtomicU64,
    app_instance_id: String,
    journal: Mutex<Option<Journal>>,
    registry: Mutex<Registry>,
    /// The run that has it may use the app, the others wait in line.
    turn: Semaphore,
    storage_valid: AtomicBool,
    memory: super::budget::MemoryBudget,
}

impl WorkflowService {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            resources: ResourceArbiter::default(),
            directory,
            token: std::sync::Mutex::new(valid_token(
                std::env::var("TAURI_CONNECTOR_WORKFLOW_TOKEN").ok(),
                "TAURI_CONNECTOR_WORKFLOW_TOKEN",
            )),
            authorization_generation: AtomicU64::new(1),
            app_instance_id: crate::identity::app_instance_id().to_owned(),
            journal: Mutex::new(None),
            registry: Mutex::new(Registry::default()),
            turn: Semaphore::new(1),
            storage_valid: AtomicBool::new(true),
            memory: super::budget::MemoryBudget::default(),
        }
    }

    pub fn set_token(&self, token: Option<String>) {
        let mut current = self.token.lock().unwrap_or_else(|p| p.into_inner());
        let next = valid_token(token, "ConnectorBuilder::workflow_token");
        if *current != next {
            self.authorization_generation.fetch_add(1, Ordering::SeqCst);
            *current = next;
        }
    }

    /// Inspection objects are scoped to the host credential generation, never
    /// to a transport connection or a copy of the credential in page state.
    ///
    /// A host without a workflow token runs in debug mode: discovery, health,
    /// rich screenshots, picker and capture stay usable without credentials.
    /// Once the host configures a token, inspection requires it.
    pub(crate) fn inspection_authorize(&self, args: &Value) -> Result<u64, Value> {
        let generation = self.authorization_generation.load(Ordering::SeqCst);
        if self.token_configured() {
            self.authorize(args)?;
        }
        if !self.inspection_authorized(generation) {
            return Err(error(
                "unauthorized",
                "Inspection authorization was revoked",
            ));
        }
        Ok(generation)
    }

    pub(crate) fn inspection_authorized(&self, generation: u64) -> bool {
        self.authorization_generation.load(Ordering::SeqCst) == generation
    }

    /// Whether the host configured a workflow token of at least 32 bytes.
    pub(crate) fn token_configured(&self) -> bool {
        self.token
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    pub(crate) fn reserve_inspection_memory(
        &self,
        bytes: usize,
    ) -> Result<super::budget::Reservation, Value> {
        loop {
            if let Ok(reservation) = self.memory.try_reserve(bytes) {
                return Ok(reservation);
            }
            // Finished runs only stay in memory while nobody else needs it.
            if !self.registry.try_lock().is_ok_and(|mut runs| runs.evict()) {
                return Err(error(
                    "resource_busy",
                    "Shared retention memory budget exhausted",
                ));
            }
        }
    }

    pub fn disable_storage(&self) {
        self.storage_valid.store(false, Ordering::SeqCst);
    }

    pub(crate) fn authorize(&self, args: &Value) -> Result<String, Value> {
        let token = self.token.lock().unwrap_or_else(|p| p.into_inner());
        let expected = token.as_deref().ok_or_else(|| {
            error(
                "unauthorized",
                "Workflow access requires a host-configured token of at least 32 bytes",
            )
        })?;
        let supplied = args
            .get("authToken")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut difference = expected.len() ^ supplied.len();
        for (a, b) in expected.bytes().zip(supplied.bytes()) {
            difference |= (a ^ b) as usize;
        }
        if difference != 0 {
            return Err(error(
                "unauthorized",
                "Workflow credential is missing or invalid",
            ));
        }
        Ok(expected.to_string())
    }

    /// The journal, opened on first use and again after a failure: what went
    /// wrong may have been put right since.
    async fn store(&self) -> Result<Journal, Value> {
        if !self.storage_valid.load(Ordering::SeqCst) {
            return Err(self.unavailable("the app has no data directory"));
        }
        let mut current = self.journal.lock().await;
        if let Some(journal) = current.as_ref().filter(|journal| !journal.has_failed()) {
            return Ok(journal.clone());
        }
        let directory = self.directory.clone();
        let journal = tokio::task::spawn_blocking(move || Journal::open(&directory))
            .await
            .map_err(|_| self.unavailable("opening it was interrupted"))?
            .map_err(|error| self.unavailable(error.message()))?;
        *current = Some(journal.clone());
        Ok(journal)
    }

    /// The journal for calls that add nothing to it. One that takes no more
    /// records still knows the caller and its runs, so a broken disk does not
    /// keep anybody from reading or cancelling a run.
    async fn readable(&self) -> Result<Journal, Value> {
        match self.store().await {
            Ok(journal) => Ok(journal),
            Err(error) => self.journal.lock().await.clone().ok_or(error),
        }
    }

    fn unavailable(&self, cause: &str) -> Value {
        json!({
            "code":"persistence_unavailable",
            "stage":"workflow",
            "message":format!("Workflow journal is unavailable: {cause}"),
            "path":self.directory.display().to_string(),
            // Nothing ran, and the next call opens the journal again. Platforms
            // without private files never have one.
            "retryableBeforeDispatch":cfg!(unix)
        })
    }

    /// A run as the journal remembers it: its last report and nothing else.
    fn recovered(&self, record: JournalRecord) -> Run {
        let mut run = Run {
            spec: None,
            report: record.report,
            outcomes: BTreeMap::new(),
            contexts: HashMap::new(),
            index: 0,
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
            executing: false,
            run_key_hash: record.run_key_hash,
            spec_hash: record.spec_hash,
            principal_hash: record.principal_hash,
            secrets: Vec::new(),
            events: Vec::new(),
            evidence: BTreeMap::new(),
            spec_bytes: 0,
            reservation: self.memory.empty(),
        };
        run.report["recoveredFromJournal"] = json!(true);
        // Whatever the run held or waited for ended with its process.
        if record.app_instance_id != self.app_instance_id && !run.finished() {
            run.report["status"] = json!("interrupted");
            run.report["reason"] = json!("app_instance_changed");
        }
        run.report["allowedNextActions"] = json!(run.allowed_actions());
        run
    }

    /// Why a run that was read back from the journal cannot be changed.
    fn read_only(&self, run: &Run) -> Value {
        if run.report["appInstanceId"] == self.app_instance_id.as_str() {
            error(
                "run_expired",
                "Only the report of this run is kept; use a new runKey to run it again",
            )
        } else {
            error(
                "app_instance_changed",
                "Historical runs are read-only after application restart",
            )
        }
    }

    /// `resourceIsolation` as it is now: a late answer, a release, a restart or
    /// time ends a quarantine without touching the run.
    fn isolation(&self, report: &Value) -> &'static str {
        let request_id = &report["blockedOutcome"]["dispatch"]["requestId"];
        let held = self.resources.list();
        let mut held = held["quarantined"].as_array().into_iter().flatten();
        if request_id.is_string() && held.any(|quarantine| quarantine["requestId"] == *request_id) {
            "quarantined"
        } else {
            "released"
        }
    }

    async fn find(
        &self,
        run_id: &str,
        principal_hash: &str,
        journal: &Journal,
    ) -> Result<Arc<Mutex<Run>>, Value> {
        let live = self.registry.lock().await.runs.get(run_id).cloned();
        let run = match live {
            Some(run) => Some(run),
            None => journal
                .find(Lookup::Run(run_id.into()))
                .await
                .map_err(|error| self.unavailable(error.message()))?
                .map(|record| Arc::new(Mutex::new(self.recovered(record)))),
        };
        if let Some(run) = run
            && run.lock().await.principal_hash == principal_hash
        {
            return Ok(run);
        }
        let directory = self.directory.clone();
        let copies = tokio::task::spawn_blocking(move || super::journal::copies(&directory))
            .await
            .unwrap_or_default();
        let mut message = "Unknown workflow run".to_string();
        if !copies.is_empty() {
            message += ". It may be among the records that were moved to ";
            message += &copies.join(", ");
        }
        Err(error("run_not_found", &message))
    }

    async fn checkpoint(&self, run: &mut Run, event: &str) -> Result<(), Value> {
        let revision = run.report["revision"].as_u64().unwrap_or(0) + 1;
        run.report["revision"] = json!(revision);
        run.report["cursor"] = json!(revision);
        run.report["checkpointId"] = json!(uuid::Uuid::new_v4().to_string());
        run.report["allowedNextActions"] = json!(run.allowed_actions());
        let status = run.report["status"].clone();
        run.events
            .push(json!({"seq":revision,"event":event,"status":status}));
        if run.events.len() > 256 {
            run.events.remove(0);
            run.report["coverage"]["truncated"] = json!(true);
        }
        let mut persisted = super::security::journal_report(&run.report, &run.secrets);
        // Journal history is diagnostic-only: never persist value bindings or input-bearing evidence.
        persisted.as_object_mut().unwrap().remove("steps");
        if let Some(outcome) = persisted
            .get_mut("blockedOutcome")
            .and_then(Value::as_object_mut)
        {
            outcome.remove("data");
        }
        let record = JournalRecord {
            run_id: run.report["runId"].as_str().unwrap().into(),
            revision,
            event_seq: revision,
            event: event.into(),
            app_instance_id: self.app_instance_id.clone(),
            spec_hash: run.spec_hash.clone(),
            run_key_hash: run.run_key_hash.clone(),
            principal_hash: run.principal_hash.clone(),
            report: persisted,
        };
        let saved = match self.store().await {
            Ok(journal) => journal
                .append(record)
                .await
                .map_err(|error| self.unavailable(error.message())),
            Err(error) => Err(error),
        };
        let warning = saved.as_ref().err().map(|error| {
            let cause = error["message"].as_str().unwrap_or_default();
            json!(format!(
                "Only memory has the present state of this run, so a restart loses it. {cause}"
            ))
        });
        put(&mut run.report, "persistenceWarning", warning);
        saved
    }

    async fn create(
        self: &Arc<Self>,
        spec: WorkflowSpec,
        principal: &str,
        backend: Arc<dyn Backend>,
    ) -> Result<Arc<Mutex<Run>>, Value> {
        let journal = self.store().await?;
        let fingerprint = |value: &Value| {
            journal
                .fingerprint(value)
                .map_err(|error| self.unavailable(error.message()))
        };
        for step in &spec.steps {
            let value = serde_json::to_value(step)
                .map_err(|_| error("invalid_spec", "Cannot encode step"))?;
            if value["op"] == "tool" && !allowed_tool(value["tool"].as_str().unwrap_or_default()) {
                return Err(error(
                    "unauthorized",
                    "Tool is not in the workflow allowlist",
                ));
            }
        }
        let normalized = serde_json::to_value(&spec)
            .map_err(|_| error("invalid_spec", "Cannot encode workflow"))?;
        let canonical = spec
            .canonical_value()
            .map_err(|_| error("invalid_spec", "Cannot normalize workflow"))?;
        let spec_hash = fingerprint(&canonical)?;
        let principal_hash = fingerprint(&json!({"principal":principal}))?;
        let run_key_hash = fingerprint(&json!({"principal":principal,"logicalKey":spec.run_key}))?;
        let mut registry = self.registry.lock().await;
        let existing = match registry.by_key.get(&run_key_hash) {
            Some(run_id) => Some(registry.runs[run_id].clone()),
            None => journal
                .find(Lookup::Key(run_key_hash.clone()))
                .await
                .map_err(|error| self.unavailable(error.message()))?
                // A run whose creation this process could not confirm never started.
                .filter(|record| {
                    record.event != "run_created" || record.app_instance_id != self.app_instance_id
                })
                .map(|record| Arc::new(Mutex::new(self.recovered(record)))),
        };
        if let Some(existing) = existing {
            if existing.lock().await.spec_hash != spec_hash {
                return Err(error(
                    "run_key_conflict",
                    "runKey is already bound to a different effective specification",
                ));
            }
            return Ok(existing);
        }
        let mut active = 0;
        for run in registry.runs.values() {
            if run.lock().await.executing {
                active += 1;
            }
        }
        if active >= MAX_LIVE_RUNS {
            return Err(error(
                "resource_busy",
                "Active and queued workflow capacity reached",
            ));
        }
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut secrets = vec![principal.to_string()];
        collect_strings(&normalized["inputs"], &mut secrets);
        for step in normalized["steps"].as_array().into_iter().flatten() {
            collect_expression_secrets(step, &mut secrets);
        }
        collect_expression_secrets(&normalized["goal"], &mut secrets);
        let report = json!({"runId":run_id,"appInstanceId":self.app_instance_id,"buildId":env!("CARGO_PKG_VERSION"),"revision":0,"cursor":0,"status":"queued","originalTestVerdict":"not_requested","goalStatus":if spec.goal.is_some(){"inconclusive"}else{"not_requested"},"recoveryOccurred":false,"mayHaveEffects":false,"summary":{"completedSteps":0,"remainingSteps":spec.steps.len()},"steps":[],"allowedNextActions":["get","cancel"],"evidenceRefs":[],"coverage":{"sources":{"dom":"not_enabled","frontendRuntime":"not_enabled","rustTrace":"not_enabled","businessState":"not_enabled"},"businessPersistence":"unobserved","correlation":"state_only","truncated":false}});
        let mut entry = Run {
            spec: Some(spec),
            report,
            outcomes: BTreeMap::new(),
            contexts: HashMap::new(),
            index: 0,
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
            executing: true,
            run_key_hash: run_key_hash.clone(),
            spec_hash,
            principal_hash,
            secrets,
            events: Vec::new(),
            evidence: BTreeMap::new(),
            // The secrets repeat strings of the spec.
            spec_bytes: estimated_bytes(&normalized).saturating_mul(2),
            reservation: self.memory.empty(),
        };
        let bytes = entry.retained_bytes();
        while registry.runs.len() >= MAX_RUNS || entry.reservation.resize(bytes).is_err() {
            if !registry.evict() {
                return Err(error(
                    "resource_busy",
                    "No memory left for another run, and no run has ended that could make room",
                ));
            }
        }
        // Nobody can see the run before its creation is durable, so a failure
        // leaves its runKey free for another attempt.
        self.checkpoint(&mut entry, "run_created").await?;
        let run = Arc::new(Mutex::new(entry));
        registry.by_key.insert(run_key_hash, run_id.clone());
        registry.runs.insert(run_id, run.clone());
        drop(registry);
        self.start(run.clone(), backend);
        Ok(run)
    }
}

fn error(code: &str, message: &str) -> Value {
    json!({"code":code,"stage":"workflow","message":message,"retryableBeforeDispatch":false})
}

/// A refusal before anything was sent to the page.
fn refused(code: &str, message: &str) -> Box<ExecutionOutcome> {
    Box::new(ExecutionOutcome::not_dispatched(WorkflowError::new(
        code,
        "preparing",
        message,
    )))
}

/// The error an outcome is about.
fn cause(outcome: Box<ExecutionOutcome>) -> WorkflowError {
    outcome.error.unwrap_or_else(|| {
        WorkflowError::new("execution_failed", "executing", "Page operation failed")
    })
}

/// Replaces a field of a report, or removes what an earlier state left there.
fn put(report: &mut Value, field: &str, value: Option<Value>) {
    let report = report.as_object_mut().expect("a report is an object");
    match value {
        Some(value) => report.insert(field.into(), value),
        None => report.remove(field),
    };
}

/// Conservative accounting for retained JSON trees and map allocation overhead.
/// This is an admission budget, not a process resident-set measurement.
fn estimated_bytes(value: &Value) -> usize {
    let children = match value {
        Value::String(s) => s.capacity(),
        Value::Array(a) => a.iter().fold(
            a.capacity().saturating_mul(std::mem::size_of::<Value>()),
            |total, v| total.saturating_add(estimated_bytes(v)),
        ),
        Value::Object(o) => o.iter().fold(0usize, |total, (key, v)| {
            total
                .saturating_add(key.capacity())
                .saturating_add(96)
                .saturating_add(estimated_bytes(v))
        }),
        _ => 0,
    };
    std::mem::size_of::<Value>().saturating_add(children)
}

fn collect_strings(value: &Value, values: &mut Vec<String>) {
    match value {
        Value::String(s) if !s.is_empty() => values.push(s.clone()),
        Value::Number(n) => values.push(n.to_string()),
        Value::Array(a) => {
            for v in a {
                collect_strings(v, values)
            }
        }
        Value::Object(o) => {
            for v in o.values() {
                collect_strings(v, values)
            }
        }
        _ => {}
    }
}

fn collect_expression_secrets(value: &Value, secrets: &mut Vec<String>) {
    if let Some(fields) = value.as_object() {
        for (key, value) in fields {
            if matches!(key.as_str(), "value" | "expected" | "key") {
                if value.is_string() || value.is_number() {
                    collect_strings(value, secrets);
                } else if let Some(literal) = value.get("literal") {
                    collect_strings(literal, secrets);
                }
            } else if key == "args" {
                collect_strings(value, secrets);
            }
            if value.is_object() {
                collect_expression_secrets(value, secrets);
            }
            if let Some(array) = value.as_array() {
                for child in array {
                    collect_expression_secrets(child, secrets);
                }
            }
        }
    }
}

impl WorkflowService {
    /// Drives a run in a task of its own. One that panics still ends its run,
    /// which would otherwise look alive and keep its place until a restart.
    fn start(self: &Arc<Self>, run: Arc<Mutex<Run>>, backend: Arc<dyn Backend>) {
        let manager = self.clone();
        tokio::spawn(async move {
            let driven = tokio::spawn(manager.clone().drive(run.clone(), backend));
            if driven.await.is_ok() {
                return;
            }
            let error = WorkflowError::new(
                "execution_failed",
                "executing",
                "The connector itself failed during this run. The error output of the app says why",
            );
            // Once a write may have been sent, nobody knows how far it came.
            let outcome = if run.lock().await.report["mayHaveEffects"] == true {
                ExecutionOutcome::unknown(error)
            } else {
                ExecutionOutcome::not_dispatched(error)
            };
            manager
                .stop(&run, "failed", "execution_failed", Some(outcome))
                .await;
        });
    }

    async fn drive(self: Arc<Self>, run: Arc<Mutex<Run>>, backend: Arc<dyn Backend>) {
        let (spec, started, cancel, notify, holder) = {
            let entry = run.lock().await;
            let run_id = entry.report["runId"].as_str().unwrap_or_default();
            (
                entry.spec.clone().unwrap(),
                entry.started,
                entry.cancel.clone(),
                entry.notify.clone(),
                format!("workflow_run {run_id}"),
            )
        };
        let deadline = started + Duration::from_millis(spec.deadline_ms);
        // A run whose time ends in line still asks for the lease: the refusal
        // names who had the app.
        let _turn = tokio::select! {
            turn=self.turn.acquire()=>turn.ok(),
            _=cancelled(&cancel,&notify)=>None,
            _=tokio::time::sleep_until(deadline.into())=>None,
        };
        // Unknown input handlers may invoke the backend and alter focus. This conservative
        // lease covers the entire segment and is inherited by internal tool execution.
        // Other tools only delay a run, a quarantine stops it at once.
        let request = LeaseRequest::exclusive(["backend", "ui"]).held_by(holder);
        let lease = tokio::select! {
            lease=self.resources.acquire_within(request,remaining(deadline))=>lease,
            _=cancelled(&cancel,&notify)=>Err(Value::Null),
        };
        let lease = match lease {
            Ok(lease) => lease,
            Err(busy) => {
                let mut outcome = ExecutionOutcome::not_dispatched(WorkflowError::new(
                    "resource_busy",
                    "acquiring",
                    busy["message"].as_str().unwrap_or_default(),
                ));
                outcome.data = json!({"holders":busy["holders"],"quarantines":busy["quarantines"]});
                self.hold(&run, Box::new(outcome)).await;
                return;
            }
        };
        let saved = {
            let mut entry = run.lock().await;
            entry.report["status"] = json!("running");
            self.checkpoint(&mut entry, "run_started").await
        };
        if let Err(error) = saved {
            self.hold(&run, unsaved(error)).await;
            return;
        }
        // A continuation rechecks the last verified boundary before touching the
        // remaining plan. Completed actions are never executed a second time.
        let previous = {
            let entry = run.lock().await;
            if entry.report["recoveryOccurred"] == true && entry.index > 0 {
                spec.steps[entry.index - 1]
                    .expect
                    .as_ref()
                    .map(|condition| {
                        let window = spec.steps[entry.index - 1]
                            .window_id
                            .clone()
                            .unwrap_or_else(|| spec.window_id.clone());
                        (
                            window.clone(),
                            resolve_condition(condition, &spec.inputs, &entry.outcomes),
                            entry.contexts.get(&window).cloned().unwrap_or(Value::Null),
                            results_data(&entry.outcomes),
                        )
                    })
            } else {
                None
            }
        };
        if let Some((window, condition, context, results)) = previous {
            let checked = match condition {
                Ok(condition) => observe_condition(
                    &*backend,
                    &window,
                    &serde_json::to_value(condition).unwrap(),
                    &context,
                    &results,
                    (Instant::now() + Duration::from_millis(spec.defaults.locator_timeout_ms))
                        .min(deadline),
                    &cancel,
                    &notify,
                )
                .await
                .map_err(cause),
                Err(error) => Err(error),
            };
            if let Err(mut error) = checked {
                if cancel.load(Ordering::SeqCst) {
                    self.stop(&run, "cancelled", "cancel_requested", None).await;
                    return;
                }
                // A check cut short by the run deadline proves nothing about the
                // boundary, and one that never saw the page says why. Only a
                // condition that stayed false is a failed precondition.
                if error.code == "condition_timeout" && Instant::now() < deadline {
                    error.code = "precondition_failed".into();
                    error.message = format!(
                        "The last verified boundary no longer holds. {}",
                        error.message
                    );
                }
                let outcome = Box::new(ExecutionOutcome::not_dispatched(error));
                self.hold(&run, outcome).await;
                return;
            }
        }
        loop {
            let index = run.lock().await.index;
            if index >= spec.steps.len() {
                break;
            }
            if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                let outcome = refused(
                    "condition_timeout",
                    "The run deadline passed before this step could start",
                );
                self.hold(&run, outcome).await;
                return;
            }
            let step_started = Instant::now();
            let step_deadline = (step_started
                + Duration::from_millis(
                    spec.steps[index]
                        .timeout_ms
                        .unwrap_or(spec.defaults.step_timeout_ms),
                ))
            .min(deadline);
            let resolved = {
                let entry = run.lock().await;
                resolve_step(&spec.steps[index], &spec.inputs, &entry.outcomes)
            };
            let step = match resolved {
                Ok(s) => s,
                Err(e) => {
                    self.hold(&run, Box::new(ExecutionOutcome::not_dispatched(e)))
                        .await;
                    return;
                }
            };
            let window = step
                .window_id
                .as_deref()
                .unwrap_or(&spec.window_id)
                .to_string();
            let mut step_value = serde_json::to_value(&step).unwrap();
            let operation = step_value["op"].as_str().unwrap().to_string();
            let writing = matches!(operation.as_str(), "click" | "fill" | "type" | "press");
            let observation_id = uuid::Uuid::new_v4().to_string();
            let request_id = uuid::Uuid::new_v4().to_string();
            let mut context = {
                let entry = run.lock().await;
                entry.contexts.get(&window).cloned().unwrap_or_else(
                    || json!({"appInstanceId":self.app_instance_id,"windowId":window}),
                )
            };
            let prepare = json!({"cmd":"prepare","observationId":observation_id,"context":context,"step":step_value,"condition":step_value.get("expect"),"timeoutMs":remaining_ms(step_deadline)});
            let prepared = bounded_call(
                &*backend,
                &window,
                prepare,
                step_deadline,
                uuid::Uuid::new_v4().to_string(),
                false,
            )
            .await;
            let prepared = match prepared {
                Ok(v) if v["ok"] == true && v["ready"] == true => Ok(v),
                Ok(v) => Err(page_error(&v, "observation_failed")),
                Err(outcome) => Err(cause(outcome)),
            }
            .and_then(|prepared| {
                if context.get("pageEpoch").is_some()
                    && context["pageEpoch"] != prepared["context"]["pageEpoch"]
                {
                    return Err(WorkflowError::new(
                        "target_changed",
                        "preparing",
                        "Page identity changed",
                    ));
                }
                Ok(prepared)
            });
            let prepared = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    // Preparing only looks at the page, so the step was not sent.
                    cleanup(&*backend, &window, &observation_id, &context).await;
                    self.hold(&run, Box::new(ExecutionOutcome::not_dispatched(error)))
                        .await;
                    return;
                }
            };
            context = prepared["context"].clone();
            context["pollIntervalMs"] = json!(spec.defaults.poll_interval_ms);
            let mut saved = {
                let mut entry = run.lock().await;
                entry.contexts.insert(window.clone(), context.clone());
                entry.report["coverage"]["sources"]["dom"] = json!("available");
                entry.report["blockedStep"] = json!(step.id);
                entry.report["dispatchContext"] = super::security::dispatch_metadata(&context);
                entry.report["dispatchContext"]["requestId"] = json!(request_id);
                entry.report["dispatchContext"]["windowId"] = json!(window);
                entry.report["dispatchContext"]["attempt"] = json!(1);
                self.checkpoint(&mut entry, "step_prepared").await
            };
            let on_time = || !cancel.load(Ordering::SeqCst) && Instant::now() < step_deadline;
            if saved.is_ok() && writing && on_time() {
                let mut entry = run.lock().await;
                entry.report["mayHaveEffects"] = json!(true);
                saved = self.checkpoint(&mut entry, "step_dispatch_intent").await;
            }
            let ready = match saved {
                Err(error) => Err(unsaved(error)),
                Ok(()) if on_time() => Ok(()),
                Ok(()) => Err(refused(
                    "condition_timeout",
                    "The step ran out of time while it was prepared",
                )),
            };
            if let Err(outcome) = ready {
                cleanup(&*backend, &window, &observation_id, &context).await;
                self.hold(&run, outcome).await;
                return;
            }
            let execution_started = Instant::now();
            let outcome = if operation == "wait" {
                let results = results_data(&run.lock().await.outcomes);
                match wait_condition(
                    &*backend,
                    &window,
                    &step_value["condition"],
                    &context,
                    &observation_id,
                    &results,
                    step_deadline,
                    &cancel,
                    &notify,
                )
                .await
                {
                    Ok(data) => ExecutionOutcome::completed(data, EffectStatus::None),
                    Err(outcome) => *outcome,
                }
            } else {
                let mut request = if operation == "tool" {
                    json!({"cmd":"tool","tool":step_value["tool"],"args":step_value["args"]})
                } else {
                    json!({"cmd":"execute","observationId":observation_id,"context":context,"step":step_value})
                };
                let locator_deadline = (Instant::now()
                    + Duration::from_millis(spec.defaults.locator_timeout_ms))
                .min(step_deadline);
                // What the page last said was missing.
                let mut missing = None;
                let response = loop {
                    if cancel.load(Ordering::SeqCst) {
                        break Err(refused(
                            "cancel_requested",
                            "Cancellation requested before dispatch",
                        ));
                    }
                    if operation != "tool" {
                        let left = remaining_ms(step_deadline);
                        request["timeoutMs"] = json!(left);
                        // The page must not act once the step's time is up.
                        request["dispatchBeforeMs"] = json!(crate::handlers::now_ms() + left);
                    }
                    let mut response = bounded_call(
                        &*backend,
                        &window,
                        request.clone(),
                        step_deadline,
                        request_id.clone(),
                        writing,
                    )
                    .await;
                    let out_of_time = response.as_ref().is_err_and(|outcome| {
                        let error = outcome.error.as_ref();
                        error.is_some_and(|error| error.code == "condition_timeout")
                    });
                    // An attempt there was no time for says less than the one before.
                    if out_of_time && let Some(answer) = missing.take() {
                        response = Ok(answer);
                    }
                    let look_again = response.as_ref().is_ok_and(|value| {
                        value["ok"] == false
                            && value["dispatched"] == false
                            && matches!(
                                value["error"]["code"].as_str(),
                                Some(
                                    "target_not_found"
                                        | "not_actionable"
                                        | "ambiguous_target"
                                        | "semantic_budget_exceeded"
                                )
                            )
                    });
                    if look_again && Instant::now() < locator_deadline {
                        let next =
                            Instant::now() + Duration::from_millis(spec.defaults.poll_interval_ms);
                        tokio::select! {
                            _=tokio::time::sleep_until(next.min(locator_deadline).into())=>{},
                            _=cancelled(&cancel,&notify)=>{},
                        }
                    }
                    // Out of time, the page's last answer says what was missing.
                    // Another attempt could only say that the time is up.
                    if !look_again || Instant::now() >= locator_deadline {
                        break response;
                    }
                    missing = response.ok();
                };
                match response {
                    Ok(value) if value["ok"] == true && value["dispatched"] == writing => {
                        let mut out = ExecutionOutcome::completed(
                            value["data"].clone(),
                            if writing {
                                EffectStatus::Confirmed
                            } else {
                                EffectStatus::None
                            },
                        );
                        out.effect_scope = value
                            .get("effectScope")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        out
                    }
                    Ok(value) => {
                        let e = page_error(&value, "protocol_mismatch");
                        if value["dispatched"] == true {
                            ExecutionOutcome::failed(
                                e,
                                if writing {
                                    EffectStatus::Possible
                                } else {
                                    EffectStatus::None
                                },
                            )
                        } else if value["dispatched"] == false {
                            ExecutionOutcome::not_dispatched(e)
                        } else if writing {
                            ExecutionOutcome::unknown(WorkflowError::new(
                                "protocol_mismatch",
                                "executing",
                                "Page response did not establish dispatch state",
                            ))
                        } else {
                            ExecutionOutcome::failed(e, EffectStatus::None)
                        }
                    }
                    Err(outcome) => *outcome,
                }
            };
            let mut outcome = outcome;
            outcome.timing = json!({"preparingMs":execution_started.duration_since(step_started).as_millis(),"executionMs":execution_started.elapsed().as_millis()});
            // A result is kept for later steps and in the report.
            let result_bytes = estimated_bytes(&outcome.data).saturating_mul(2);
            if !self.make_room(&run, result_bytes).await {
                outcome.data = Value::Null;
                outcome.error = Some(WorkflowError::new(
                    "capture_incomplete",
                    "retaining",
                    "Result exceeded the remaining host retention budget",
                ));
                outcome.verification = VerificationStatus::Inconclusive;
                outcome.coverage = json!({"truncated":true});
            }
            outcome.dispatch = super::security::dispatch_metadata(&context);
            outcome.dispatch["requestId"] = json!(request_id);
            outcome.dispatch["windowId"] = json!(window);
            outcome.dispatch["dispatched"] =
                json!(writing && outcome.execution != ExecutionStatus::NotDispatched);
            outcome.coverage["correlation"] = json!("state_only");
            outcome.coverage["businessPersistence"] = json!("unobserved");
            // Only a write that may still be running isolates the app. The request ID
            // lets its late answer end that.
            let quarantined = outcome.execution == ExecutionStatus::OutcomeUnknown
                && outcome.effect != EffectStatus::None;
            if quarantined {
                lease.quarantine_request("outcome_unknown", Some(&request_id));
            }
            // Preserve the completion result before verification or optional evidence work.
            let saved = {
                let mut entry = run.lock().await;
                entry.report["blockedOutcome"] = serde_json::to_value(&outcome).unwrap();
                if quarantined {
                    entry.report["resourceIsolation"] = json!("quarantined");
                }
                self.checkpoint(&mut entry, "step_execution_result").await
            };
            if let Err(error) = saved {
                cleanup(&*backend, &window, &observation_id, &context).await;
                outcome
                    .error
                    .get_or_insert_with(|| reported(&error, "persistence_unavailable"));
                self.stop(&run, "paused", "persistence_unavailable", Some(outcome))
                    .await;
                return;
            }
            let verification_started = Instant::now();
            if outcome.execution == ExecutionStatus::Completed
                && outcome.error.is_none()
                && step.expect.is_some()
            {
                let mut results = results_data(&run.lock().await.outcomes);
                results.insert(step.id.clone(), outcome.data.clone());
                let expectation = step_value.take()["expect"].clone();
                match wait_condition(
                    &*backend,
                    &window,
                    &expectation,
                    &context,
                    &observation_id,
                    &results,
                    step_deadline,
                    &cancel,
                    &notify,
                )
                .await
                {
                    Ok(_) => outcome.verification = VerificationStatus::Passed,
                    Err(failure) => {
                        let mut e = cause(failure);
                        if e.code == "condition_timeout" {
                            e.code = "postcondition_failed".into();
                        }
                        outcome.verification = if e.code == "cancel_requested" {
                            VerificationStatus::Inconclusive
                        } else {
                            VerificationStatus::Failed
                        };
                        outcome.error = Some(e);
                    }
                }
            }
            outcome.timing["verificationMs"] = json!(verification_started.elapsed().as_millis());
            outcome.timing["totalMs"] = json!(step_started.elapsed().as_millis());
            if !outcome.is_success(step.expect.is_some()) {
                let evidence_started = Instant::now();
                let grace = spec.defaults.failure_evidence_grace_ms;
                let evidence_bytes = step
                    .evidence
                    .as_ref()
                    .unwrap_or(&spec.evidence)
                    .max_inline_bytes
                    .min(2048);
                let evidence_request = json!({"cmd":"evidence","context":context,"observationId":observation_id,"target":serde_json::to_value(&step).unwrap().get("target"),"maxBytes":evidence_bytes});
                let evidence = if grace == 0 {
                    None
                } else {
                    tokio::time::timeout(
                        Duration::from_millis(grace),
                        backend.call(
                            &window,
                            evidence_request,
                            grace,
                            uuid::Uuid::new_v4().to_string(),
                        ),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                };
                if let Some(value) = evidence {
                    let mut entry = run.lock().await;
                    let id = uuid::Uuid::new_v4().to_string();
                    // Only structural details are retained; raw DOM values/text are not evidence-safe.
                    entry.evidence.insert(id.clone(),json!({"captureKind":"scoped_snapshot","context":super::security::dispatch_metadata(&context),"available":value["ok"]==true,"details":{"elements":value["elements"],"scope":value["scope"],"truncated":value["truncated"]}}));
                    entry.report["evidenceRefs"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!(id));
                    outcome.evidence_refs.push(id);
                }
                outcome.timing["evidenceMs"] = json!(evidence_started.elapsed().as_millis());
                cleanup(&*backend, &window, &observation_id, &context).await;
                if outcome.execution == ExecutionStatus::NotDispatched {
                    self.hold(&run, Box::new(outcome)).await;
                    return;
                }
                let reason = outcome
                    .error
                    .as_ref()
                    .map(|e| e.code.as_str())
                    .unwrap_or("execution_failed")
                    .to_string();
                self.stop(
                    &run,
                    if cancel.load(Ordering::SeqCst) {
                        "cancelled"
                    } else {
                        "paused"
                    },
                    &reason,
                    Some(outcome),
                )
                .await;
                return;
            }
            cleanup(&*backend, &window, &observation_id, &context).await;
            let saved = {
                let mut entry = run.lock().await;
                entry.outcomes.insert(step.id.clone(), outcome.clone());
                entry.index += 1;
                entry.report["steps"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"id":step.id,"status":"succeeded","outcome":outcome}));
                entry.report["summary"] = json!({"completedSteps":entry.index,"remainingSteps":spec.steps.len()-entry.index});
                put(&mut entry.report, "blockedOutcome", None);
                put(&mut entry.report, "blockedStep", None);
                self.checkpoint(&mut entry, "step_verification_result")
                    .await
            };
            if let Err(error) = saved {
                self.hold(&run, unsaved(error)).await;
                return;
            }
        }
        if cancel.load(Ordering::SeqCst) {
            self.stop(&run, "cancelled", "cancel_requested", None).await;
            return;
        }
        if let Some(goal) = &spec.goal {
            let (condition, context, results) = {
                let entry = run.lock().await;
                (
                    resolve_condition(goal, &spec.inputs, &entry.outcomes),
                    entry.contexts.get(&spec.window_id).cloned().unwrap_or_else(
                        || json!({"appInstanceId":self.app_instance_id,"windowId":spec.window_id}),
                    ),
                    results_data(&entry.outcomes),
                )
            };
            let verdict = match condition {
                Ok(condition) => observe_condition(
                    &*backend,
                    &spec.window_id,
                    &serde_json::to_value(condition).unwrap(),
                    &context,
                    &results,
                    deadline,
                    &cancel,
                    &notify,
                )
                .await
                .map(|_| ())
                .map_err(cause),
                Err(e) => Err(e),
            };
            if let Err(e) = verdict {
                if cancel.load(Ordering::SeqCst) {
                    self.stop(&run, "cancelled", "cancel_requested", None).await;
                    return;
                }
                {
                    let mut entry = run.lock().await;
                    entry.report["goalStatus"] = json!("failed");
                    entry.report["goalError"] = json!(e);
                }
                self.stop(&run, "failed", &e.code, None).await;
                return;
            }
            run.lock().await.report["goalStatus"] = json!("passed");
        }
        self.stop(&run, "completed", "", None).await;
    }

    /// Stops before the step at hand was sent. The run can go on from there
    /// unless somebody cancelled it or its time is up.
    async fn hold(&self, run: &Mutex<Run>, outcome: Box<ExecutionOutcome>) {
        let (cancelled, expired) = {
            let entry = run.lock().await;
            (entry.cancel.load(Ordering::SeqCst), entry.expired())
        };
        if cancelled {
            self.stop(run, "cancelled", "cancelled_before_dispatch", None)
                .await;
            return;
        }
        let status = if expired { "failed" } else { "paused" };
        let reason = outcome
            .error
            .as_ref()
            .map_or("execution_failed", |error| error.code.as_str())
            .to_string();
        self.stop(run, status, &reason, Some(*outcome)).await;
    }

    async fn stop(
        &self,
        run: &Mutex<Run>,
        status: &str,
        reason: &str,
        outcome: Option<ExecutionOutcome>,
    ) {
        let mut entry = run.lock().await;
        entry.executing = false;
        entry.report["status"] = json!(status);
        put(
            &mut entry.report,
            "reason",
            (!reason.is_empty()).then(|| json!(reason)),
        );
        // The intent recorded before a dispatch says nothing about a step that
        // was refused after all.
        let has_effect = |outcome: &ExecutionOutcome| outcome.effect != EffectStatus::None;
        let may_have_effects =
            entry.outcomes.values().any(has_effect) || outcome.as_ref().is_some_and(has_effect);
        entry.report["mayHaveEffects"] = json!(may_have_effects);
        let unknown = outcome
            .as_ref()
            .is_some_and(|o| o.execution == ExecutionStatus::OutcomeUnknown);
        let blocked_step = entry
            .spec
            .as_ref()
            .filter(|_| outcome.is_some())
            .and_then(|spec| spec.steps.get(entry.index))
            .map(|step| json!(step.id));
        put(&mut entry.report, "blockedStep", blocked_step);
        let blocked_outcome = outcome.map(|outcome| serde_json::to_value(outcome).unwrap());
        put(&mut entry.report, "blockedOutcome", blocked_outcome);
        let old = entry.report["originalTestVerdict"]
            .as_str()
            .unwrap_or("not_requested");
        if !matches!(old, "failed" | "inconclusive") {
            entry.report["originalTestVerdict"] = json!(if status == "completed" {
                "passed"
            } else if unknown || status == "cancelled" {
                "inconclusive"
            } else {
                "failed"
            });
        }
        let _ = self.checkpoint(&mut entry, &format!("run_{status}")).await;
        entry.settle();
        entry.notify.notify_waiters();
    }

    /// Charges `extra` bytes for `run` on top of what it holds, if need be in
    /// place of runs that have ended.
    async fn make_room(&self, run: &Mutex<Run>, extra: usize) -> bool {
        loop {
            {
                let mut entry = run.lock().await;
                let bytes = entry.retained_bytes().saturating_add(extra);
                if entry.reservation.resize(bytes).is_ok() {
                    return true;
                }
            }
            if !self.registry.lock().await.evict() {
                return false;
            }
        }
    }
}

/// Resolves once the run is cancelled, also when that was asked for earlier.
async fn cancelled(cancel: &AtomicBool, notify: &Notify) {
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        // `notify_waiters` only reaches waiters that are already registered.
        notified.as_mut().enable();
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn remaining_ms(deadline: Instant) -> u64 {
    remaining(deadline).as_millis().min(u64::MAX as u128) as u64
}

/// The error a JSON report describes, or a general one if it does not.
fn reported(report: &Value, fallback: &str) -> WorkflowError {
    serde_json::from_value(report.clone())
        .unwrap_or_else(|_| WorkflowError::new(fallback, "executing", "Page operation failed"))
}

/// A step that was not sent because its record could not be written.
fn unsaved(error: Value) -> Box<ExecutionOutcome> {
    Box::new(ExecutionOutcome::not_dispatched(reported(
        &error,
        "persistence_unavailable",
    )))
}

fn page_error(value: &Value, fallback: &str) -> WorkflowError {
    let mut error = reported(&value["error"], fallback);
    // The page runtime has its own words for a page that was replaced.
    if matches!(error.code.as_str(), "stale_context" | "runtime_missing") {
        error.code = "target_changed".into();
    }
    error
}

fn results_data(outcomes: &BTreeMap<String, ExecutionOutcome>) -> BTreeMap<String, Value> {
    outcomes
        .iter()
        .map(|(k, v)| (k.clone(), v.data.clone()))
        .collect()
}

async fn bounded_call(
    backend: &dyn Backend,
    window: &str,
    request: Value,
    deadline: Instant,
    request_id: String,
    writing: bool,
) -> Result<Value, Box<ExecutionOutcome>> {
    if Instant::now() >= deadline {
        return Err(refused(
            "condition_timeout",
            "No remaining execution budget",
        ));
    }
    let answer_by = if writing {
        deadline + ANSWER_GRACE
    } else {
        deadline
    };
    let give_up = if writing {
        answer_by + BACKEND_MARGIN
    } else {
        answer_by
    };
    let answer = tokio::time::timeout_at(
        give_up.into(),
        backend.call(window, request, remaining_ms(answer_by), request_id),
    )
    .await
    .unwrap_or_else(|_| {
        Err(Box::new(ExecutionOutcome::unknown(WorkflowError::new(
            "outcome_unknown",
            "executing",
            "Operation exceeded its remaining deadline",
        ))))
    })
    .and_then(|value| {
        // The page runtime's word for a request that reached it too late.
        if value["error"]["code"] == "deadline_expired" {
            return Err(refused(
                "condition_timeout",
                "The request reached the page too late",
            ));
        }
        Ok(value)
    });
    // On its way to the page, the time left is rounded down to whole milliseconds
    // several times, so the bridge and the page give up a little too early.
    if answer.is_err() && remaining(deadline) < Duration::from_millis(10) {
        tokio::time::sleep_until(deadline.into()).await;
    }
    let late = Instant::now() >= deadline;
    answer.map_err(|mut outcome| {
        // Unanswered, a read has done nothing and can simply be asked again.
        if !writing {
            outcome.effect = EffectStatus::None;
            if outcome.execution == ExecutionStatus::OutcomeUnknown {
                let code = if late {
                    "condition_timeout"
                } else {
                    "observation_failed"
                };
                let mut error = cause(outcome);
                error.code = code.into();
                return Box::new(ExecutionOutcome::failed(error, EffectStatus::None));
            }
        }
        // Without time left to send a request, the bridge names no code, or one
        // that says the page was too busy.
        if late
            && outcome.execution == ExecutionStatus::NotDispatched
            && let Some(error) = &mut outcome.error
            && matches!(
                error.code.as_str(),
                "execution_failed" | "execution_timeout"
            )
        {
            error.code = "condition_timeout".into();
        }
        outcome
    })
}

#[allow(clippy::too_many_arguments)]
async fn observe_condition(
    backend: &dyn Backend,
    window: &str,
    condition: &Value,
    context: &Value,
    results: &BTreeMap<String, Value>,
    deadline: Instant,
    cancel: &AtomicBool,
    notify: &Notify,
) -> Result<Value, Box<ExecutionOutcome>> {
    let id = uuid::Uuid::new_v4().to_string();
    let prepared=bounded_call(backend,window,json!({"cmd":"prepare","observationId":id,"context":context,"condition":condition,"results":results,"timeoutMs":remaining_ms(deadline)}),deadline,uuid::Uuid::new_v4().to_string(),false).await;
    let result = match prepared {
        Ok(value) if value["ok"] == true && value["ready"] == true => {
            wait_condition(
                backend, window, condition, context, &id, results, deadline, cancel, notify,
            )
            .await
        }
        Ok(value) => Err(unread(page_error(&value, "observation_failed"))),
        Err(outcome) => Err(outcome),
    };
    cleanup(backend, window, &id, context).await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn wait_condition(
    backend: &dyn Backend,
    window: &str,
    condition: &Value,
    context: &Value,
    observation_id: &str,
    results: &BTreeMap<String, Value>,
    deadline: Instant,
    cancel: &AtomicBool,
    notify: &Notify,
) -> Result<Value, Box<ExecutionOutcome>> {
    let cancel_requested = || {
        unread(WorkflowError::new(
            "cancel_requested",
            "waiting",
            "Cancellation requested",
        ))
    };
    // What kept the condition from being checked when the page was last asked.
    let mut issue: Option<WorkflowError> = None;
    let mut asked = false;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(cancel_requested());
        }
        if Instant::now() >= deadline {
            return Err(unmet(issue));
        }
        let request = json!({"cmd":"condition","condition":condition,"context":context,"observationId":observation_id,"results":results,"timeoutMs":remaining_ms(deadline)});
        let response = tokio::select! {
            value=bounded_call(backend,window,request,deadline,uuid::Uuid::new_v4().to_string(),false)=>value,
            _=cancelled(cancel,notify)=>return Err(cancel_requested()),
        };
        match response {
            Ok(value) if value["ok"] != true => {
                return Err(unread(page_error(&value, "observation_failed")));
            }
            Ok(value) if value["satisfied"] == true => return Ok(value),
            Ok(value) => {
                issue = value["issue"]
                    .is_object()
                    .then(|| reported(&value["issue"], "observation_failed"));
            }
            Err(outcome) => match outcome.error.as_ref().map(|error| error.code.as_str()) {
                // This time the page gave no answer.
                Some("observation_failed") => issue = Some(cause(outcome)),
                // Nor was there time for one: what it said before counts.
                Some("condition_timeout") if asked => return Err(unmet(issue)),
                _ => return Err(outcome),
            },
        }
        asked = true;
        let poll = Duration::from_millis(context["pollIntervalMs"].as_u64().unwrap_or(100));
        tokio::select! {
            _=tokio::time::sleep_until((Instant::now()+poll).min(deadline).into())=>{},
            _=cancelled(cancel,notify)=>return Err(cancel_requested()),
        }
    }
}

/// A read that ended without the answer it was after.
fn unread(error: WorkflowError) -> Box<ExecutionOutcome> {
    Box::new(ExecutionOutcome::failed(error, EffectStatus::None))
}

/// A condition that was not true in time. `issue` says why it could not even
/// be checked at the end, if that was so.
fn unmet(issue: Option<WorkflowError>) -> Box<ExecutionOutcome> {
    let mut message = "Condition did not become true within the remaining deadline".to_string();
    if let Some(issue) = &issue {
        message = format!("{message}; last check: {}", issue.message);
    }
    let mut error = WorkflowError::new("condition_timeout", "waiting", message);
    error.reason = issue.map(|issue| issue.code);
    unread(error)
}

async fn cleanup(backend: &dyn Backend, window: &str, observation_id: &str, context: &Value) {
    let _ = tokio::time::timeout(
        Duration::from_millis(250),
        backend.call(
            window,
            json!({"cmd":"cleanup","observationId":observation_id,"context":context}),
            250,
            uuid::Uuid::new_v4().to_string(),
        ),
    )
    .await;
}

pub async fn call(
    name: &str,
    args: &Value,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Result<Value, Value> {
    let manager = &state.workflow;
    if name == "workflow_capabilities" {
        if !args.is_object()
            || args
                .as_object()
                .unwrap()
                .keys()
                .any(|key| key != "windowId")
            || args
                .get("windowId")
                .is_some_and(|v| v.as_str().is_none_or(str::is_empty))
        {
            return Err(error(
                "invalid_spec",
                "Capabilities accepts only an optional nonempty windowId",
            ));
        }
        let journal = manager.journal.lock().await;
        let notices = journal.as_ref().map(Journal::notices).unwrap_or_default();
        drop(journal);
        let mut capabilities = json!({"schemaVersions":[1],"modes":["strict"],"schedules":["sequential"],"ops":["click","fill","type","press","wait","query","tool"],"conditions":["element","valueEquals","textContains","attributeEquals","result","all","any"],"tools":["bridge_status","ipc_get_backend_state"],"authentication":{"required":true,"configured":manager.token.lock().unwrap_or_else(|p|p.into_inner()).is_some(),"minimumTokenBytes":32},"recovery":{"clientReconnect":true,"sameProcessContinue":"undispatched_only","restartHistory":cfg!(unix),"automaticRestartReplay":false,"unknownWriteReplay":false},"journal":{"durability":"sync_data","privateStorage":cfg!(unix),"dedupRetention":"until_journal_limit","maxRuns":MAX_RUNS,"notices":notices},"unsupported":["ref","parallel","arbitraryJavaScript","unknownIpc","transitionConditions","businessPersistence","automaticRollback","stabilityMs"],"coverage":{"correlation":"state_only","businessPersistence":"unobserved","dom":"light_dom","nativeInput":false},"limits":{"activeRuns":1,"queuedRuns":MAX_LIVE_RUNS-1,"quarantinedScopes":manager.resources.quarantined(),"maxSteps":100,"maxSpecBytes":262144,"maxDeadlineMs":300000,"retentionBudgetBytes":manager.memory.limit_bytes(),"retentionChargedBytes":manager.memory.used_bytes()}});
        capabilities["inspection"] = crate::capabilities::inspection();
        return Ok(capabilities);
    }
    let principal = manager.authorize(args)?;
    let journal = if matches!(name, "workflow_get" | "workflow_cancel") {
        manager.readable().await?
    } else {
        manager.store().await?
    };
    let principal_hash = journal
        .fingerprint(&json!({"principal":principal}))
        .map_err(|error| manager.unavailable(error.message()))?;
    let backend: Arc<dyn Backend> = Arc::new(AppBackend {
        bridge: bridge.clone(),
        app: app.cloned(),
        state: state.clone(),
        principal: principal.clone(),
    });
    let allowed: &[&str] = match name {
        "workflow_run" => &["spec", "waitMs", "authToken"],
        "workflow_get" => &[
            "runId",
            "cursor",
            "include",
            "evidenceId",
            "offset",
            "authToken",
        ],
        "workflow_cancel" => &["runId", "authToken"],
        "workflow_resume" => &[
            "runId",
            "expectedRevision",
            "checkpointId",
            "intent",
            "authToken",
        ],
        _ => return Err(error("unsupported_feature", "Unknown workflow operation")),
    };
    if !args.is_object()
        || args
            .as_object()
            .unwrap()
            .keys()
            .any(|k| !allowed.contains(&k.as_str()))
    {
        return Err(error("invalid_spec", "Unknown operation argument"));
    }
    let wait_ms = if name == "workflow_run" {
        args.get("waitMs")
            .map(|v| {
                v.as_u64()
                    .filter(|n| *n <= 30000)
                    .ok_or_else(|| error("invalid_spec", "waitMs must be 0..30000"))
            })
            .transpose()?
            .unwrap_or(1000)
    } else {
        0
    };
    if name == "workflow_resume"
        && (args
            .get("expectedRevision")
            .and_then(Value::as_u64)
            .is_none()
            || args
                .get("checkpointId")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty))
    {
        return Err(error(
            "invalid_spec",
            "Resume requires a revision and nonempty checkpointId",
        ));
    }
    let run = if name == "workflow_run" {
        let spec =
            WorkflowSpec::parse(&args["spec"]).map_err(|e| serde_json::to_value(e).unwrap())?;
        manager.create(spec, &principal, backend.clone()).await?
    } else {
        let id = args
            .get("runId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error("invalid_spec", "runId is required"))?;
        manager.find(id, &principal_hash, &journal).await?
    };
    if name == "workflow_run" {
        let until = Instant::now() + Duration::from_millis(wait_ms);
        while run.lock().await.executing && Instant::now() < until {
            tokio::time::sleep(
                Duration::from_millis(20).min(until.saturating_duration_since(Instant::now())),
            )
            .await;
        }
    }
    if name == "workflow_cancel" {
        let mut entry = run.lock().await;
        if entry.spec.is_none() && !entry.finished() {
            return Err(manager.read_only(&entry));
        }
        let paused = entry.report["status"] == "paused";
        // A run that has ended stays the way it ended.
        if (entry.executing || paused) && !entry.cancel.swap(true, Ordering::SeqCst) {
            if entry.executing {
                entry.report["status"] = json!("cancelling");
            } else {
                entry.report["status"] = json!("cancelled");
                entry.report["reason"] = json!("cancel_requested");
            }
            entry.report["cancellation"] =
                json!({"requested":true,"inFlight":entry.executing,"rollback":false});
            let _ = manager.checkpoint(&mut entry, "cancel_requested").await;
            if paused {
                entry.settle();
            }
            entry.notify.notify_waiters();
        }
    }
    if name == "workflow_resume" {
        resume_run(manager, &run, args, backend).await?;
    }
    let entry = run.lock().await;
    let mut report = entry.report.clone();
    // Time and the resource arbiter change these without an event of the run.
    report["allowedNextActions"] = json!(entry.allowed_actions());
    if report.get("resourceIsolation").is_some() {
        report["resourceIsolation"] = json!(manager.isolation(&report));
    }
    if name == "workflow_run" && !journal.notices().is_empty() {
        report["warnings"] = json!(journal.notices());
    }
    let budget = entry
        .spec
        .as_ref()
        .map(|s| s.evidence.max_inline_bytes)
        .unwrap_or(16384);
    if name == "workflow_get" {
        if let Some(evidence_id) = args.get("evidenceId") {
            let id = evidence_id
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| error("invalid_spec", "evidenceId must be a nonempty identifier"))?;
            let evidence = entry.evidence.get(id).ok_or_else(|| {
                error(
                    "run_expired",
                    "Evidence is not retained in this application instance",
                )
            })?;
            let mut wrapper = json!({"evidence":{}});
            wrapper["evidence"][id] = evidence.clone();
            let safe = super::security::public_report(&wrapper, &entry.secrets);
            let content = serde_json::to_string(&safe["evidence"][id]).unwrap();
            let offset = args
                .get("offset")
                .map(|v| {
                    v.as_u64()
                        .ok_or_else(|| error("invalid_spec", "offset must be a UTF-8 byte offset"))
                })
                .transpose()?
                .unwrap_or(0);
            let offset = usize::try_from(offset)
                .map_err(|_| error("invalid_spec", "Evidence offset is out of range"))?;
            if offset > content.len() || !content.is_char_boundary(offset) {
                return Err(error(
                    "invalid_spec",
                    "Evidence offset is not a UTF-8 character boundary",
                ));
            }
            let mut end = content
                .len()
                .min(offset.saturating_add((budget / 12).clamp(32, 1024)));
            while !content.is_char_boundary(end) {
                end -= 1;
            }
            return Ok(
                json!({"runId":entry.report["runId"],"revision":entry.report["revision"],"status":entry.report["status"],"evidencePage":{"id":id,"offset":offset,"content":&content[offset..end],"nextOffset":if end<content.len(){Some(end)}else{None},"totalBytes":content.len()}}),
            );
        }
        if args.get("offset").is_some() {
            return Err(error("invalid_spec", "offset requires evidenceId"));
        }
        let cursor = args
            .get("cursor")
            .map(|v| {
                v.as_u64()
                    .ok_or_else(|| error("invalid_spec", "cursor must be an event sequence"))
            })
            .transpose()?
            .unwrap_or(0);
        report["events"] = json!(
            entry
                .events
                .iter()
                .filter(|v| v["seq"].as_u64().unwrap_or(0) > cursor)
                .collect::<Vec<_>>()
        );
        if let Some(include) = args.get("include") {
            let includes = include
                .as_array()
                .ok_or_else(|| error("invalid_spec", "include must be an array"))?;
            if includes
                .iter()
                .any(|v| !matches!(v.as_str(), Some("steps" | "events" | "evidence")))
            {
                return Err(error("invalid_spec", "Unknown include projection"));
            }
            if includes.iter().any(|v| v == "evidence") {
                report["evidence"] = serde_json::to_value(&entry.evidence).unwrap();
            }
        }
    }
    if let Some(spec) = &entry.spec {
        for (index, step) in report["steps"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let policy = spec
                .steps
                .get(index)
                .and_then(|s| s.evidence.as_ref())
                .unwrap_or(&spec.evidence);
            if step.to_string().len() > policy.max_inline_bytes
                && let Some(outcome) = step.get_mut("outcome").and_then(Value::as_object_mut)
            {
                outcome.remove("data");
                outcome.entry("coverage").or_insert(json!({}))["truncated"] = json!(true);
            }
        }
        if let Some(policy) = spec
            .steps
            .get(entry.index)
            .and_then(|s| s.evidence.as_ref())
            && report["blockedOutcome"].to_string().len() > policy.max_inline_bytes
            && let Some(outcome) = report
                .get_mut("blockedOutcome")
                .and_then(Value::as_object_mut)
        {
            outcome.remove("data");
            outcome.entry("coverage").or_insert(json!({}))["truncated"] = json!(true);
        }
    }
    Ok(super::output::project(
        super::security::public_report(&report, &entry.secrets),
        budget,
    ))
}

async fn resume_run(
    manager: &Arc<WorkflowService>,
    run: &Arc<Mutex<Run>>,
    args: &Value,
    backend: Arc<dyn Backend>,
) -> Result<(), Value> {
    let intent = args
        .get("intent")
        .and_then(Value::as_str)
        .ok_or_else(|| error("invalid_spec", "Resume intent is required"))?;
    if !matches!(intent, "continue" | "reconcile") {
        return Err(error("unsupported_feature", "Unsupported resume intent"));
    }
    {
        let mut entry = run.lock().await;
        if args.get("expectedRevision") != entry.report.get("revision")
            || args.get("checkpointId") != entry.report.get("checkpointId")
        {
            return Err(error("stale_checkpoint", "Run revision/checkpoint changed"));
        }
        if entry.executing {
            return Err(error("resume_not_safe", "Run is still executing"));
        }
        if entry.spec.is_none() {
            return Err(manager.read_only(&entry));
        }
        let safe = if intent == "continue" {
            entry.can_continue()
        } else {
            entry.can_reconcile()
        };
        safe.map_err(|why| error("resume_not_safe", why))?;
        entry.report["recoveryOccurred"] = json!(true);
        if intent == "continue" {
            entry.executing = true;
            entry.report["status"] = json!("queued");
            // These describe the pause that ends here.
            for field in ["reason", "blockedStep", "blockedOutcome"] {
                put(&mut entry.report, field, None);
            }
            let saved = manager.checkpoint(&mut entry, "continue_requested").await;
            drop(entry);
            if let Err(error) = saved {
                manager.hold(run, unsaved(error.clone())).await;
                return Err(error);
            }
        } else {
            manager
                .checkpoint(&mut entry, "reconciliation_requested")
                .await?;
        }
    }
    if intent == "continue" {
        manager.start(run.clone(), backend);
    } else {
        reconcile(manager, run, &*backend).await?;
    }
    Ok(())
}

async fn reconcile(
    manager: &WorkflowService,
    run: &Arc<Mutex<Run>>,
    backend: &dyn Backend,
) -> Result<(), Value> {
    let (window, condition, context, results, cancel, notify) = {
        let entry = run.lock().await;
        let spec = entry.spec.as_ref().unwrap();
        entry
            .can_reconcile()
            .map_err(|why| error("resume_not_safe", why))?;
        let step = &spec.steps[entry.index];
        let window = step
            .window_id
            .clone()
            .unwrap_or_else(|| spec.window_id.clone());
        let condition = step.expect.as_ref().expect("checked just above");
        let condition = resolve_condition(condition, &spec.inputs, &entry.outcomes)
            .map_err(|e| serde_json::to_value(e).unwrap())?;
        let mut results = results_data(&entry.outcomes);
        if let Some(data) = entry.report["blockedOutcome"].get("data") {
            results.insert(step.id.clone(), data.clone());
        }
        (
            window.clone(),
            serde_json::to_value(condition).unwrap(),
            entry.contexts.get(&window).cloned().unwrap_or(Value::Null),
            results,
            AtomicBool::new(false),
            Notify::new(),
        )
    };
    let result = observe_condition(
        backend,
        &window,
        &condition,
        &context,
        &results,
        Instant::now() + Duration::from_millis(1000),
        &cancel,
        &notify,
    )
    .await;
    let mut entry = run.lock().await;
    entry.report["lateOutcome"] = json!({"verification":if result.is_ok(){"passed"}else{"inconclusive"},"correlation":"state_only","businessPersistence":"unobserved","originalActionReplayed":false,"quarantineReleased":false});
    manager
        .checkpoint(&mut entry, "reconciliation_result")
        .await?;
    Ok(())
}

// Successful durable workflow scenarios require the supported private-journal
// implementation. Non-Unix targets test the actual fail-closed contract below.
#[cfg(all(test, unix))]
#[path = "service_tests.rs"]
mod integration_tests;

#[cfg(all(test, not(unix)))]
#[path = "service_tests_no_private_journal.rs"]
mod unavailable_journal_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_authorization_generation_revokes_and_never_exposes_credentials() {
        const PRINCIPAL: &str = "fixture-service-token-32-bytes-long-12345";
        let service = WorkflowService::new(
            std::env::temp_dir().join(format!("inspection-auth-{}", uuid::Uuid::new_v4())),
        );
        service.set_token(Some(PRINCIPAL.into()));
        let generation = service
            .inspection_authorize(&json!({"authToken":PRINCIPAL}))
            .unwrap();
        assert!(service.inspection_authorized(generation));
        service.set_token(Some(PRINCIPAL.into()));
        assert!(service.inspection_authorized(generation));
        assert!(
            service
                .inspection_authorize(&json!({"authToken":"wrong-token-wrong-token-wrong-token"}))
                .is_err()
        );
        assert!(service.inspection_authorize(&json!({})).is_err());
        service.set_token(None);
        assert!(!service.inspection_authorized(generation));
        service.set_token(Some(PRINCIPAL.into()));
        assert!(!service.inspection_authorized(generation));
    }

    #[test]
    fn tokenless_debug_host_allows_inspection_but_not_workflows() {
        let service = WorkflowService::new(
            std::env::temp_dir().join(format!("inspection-debug-{}", uuid::Uuid::new_v4())),
        );
        service.set_token(None);
        let generation = service.inspection_authorize(&json!({})).unwrap();
        assert!(service.inspection_authorized(generation));
        assert_eq!(
            service.authorize(&json!({})).unwrap_err()["code"],
            "unauthorized"
        );
        // Configuring a token later revokes tokenless inspection objects.
        service.set_token(Some("t".repeat(32)));
        assert!(!service.inspection_authorized(generation));
        assert!(service.inspection_authorize(&json!({})).is_err());
    }

    #[test]
    fn short_tokens_are_ignored() {
        assert_eq!(valid_token(Some("short".into()), "test"), None);
        assert_eq!(valid_token(Some(String::new()), "test"), None);
        assert_eq!(
            valid_token(Some("k".repeat(32)), "test").as_deref(),
            Some("k".repeat(32).as_str())
        );
    }

    #[test]
    fn redaction_removes_values_keys_and_error_echoes() {
        let input = serde_json::json!({"password":"hunter2", "note":"failed: hunter2", "data":{"fromInput":{"key":"not code"}}});
        let redacted = super::super::security::redact_payload(&input, &["hunter2".to_string()]);
        assert!(!redacted.to_string().contains("hunter2"));
        assert_eq!(redacted["data"]["fromInput"]["key"], "not code");
    }

    #[test]
    fn budget_trims_data_without_erasing_unknown_outcomes() {
        let report = serde_json::json!({"status":"paused","blockedOutcome":{"execution":"outcome_unknown","effect":"possible"},"steps":[{"data":"x".repeat(20000)}]});
        let small = super::super::output::project(report, 1024);
        assert_eq!(small["blockedOutcome"]["execution"], "outcome_unknown");
        assert_eq!(small["blockedOutcome"]["effect"], "possible");
        assert!(small.to_string().len() < 2048);
    }
}
