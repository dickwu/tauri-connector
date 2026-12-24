//! Service contract tests use isolated storage and a deterministic backend.
//! These validate orchestration, never native WebView behavior.
use super::*;
use std::sync::atomic::AtomicUsize;

const PRINCIPAL: &str = "fixture-service-token-32-bytes-long-12345";
/// Only ends a test that hangs. A busy disk can take seconds for one record.
const HANG: Duration = Duration::from_secs(120);
/// The most milliseconds a run can have.
const PLENTY: u64 = 300_000;
/// Milliseconds for what has to run out of time after the page was asked. The
/// records before that can use up any limit, so a test starts with the first
/// and goes on to the next until its run got far enough.
const LIMITS: [u64; 3] = [250, 2_500, 25_000];

/// Answers that a test gives instead of the usual one, as long as they last.
type Answers = Mutex<Option<Box<dyn Iterator<Item = Value> + Send>>>;

#[derive(Default)]
struct MockBackend {
    dispatches: AtomicUsize,
    effects: AtomicUsize,
    conditions: AtomicUsize,
    cleanups: AtomicUsize,
    prepares: AtomicUsize,
    ready: AtomicBool,
    satisfied: AtomicBool,
    lose_response: AtomicBool,
    reject_prepare: AtomicBool,
    reject_prepare_number: AtomicUsize,
    prepare_past_deadline: AtomicBool,
    stall_condition: AtomicBool,
    timeout_next_condition: AtomicBool,
    condition_timeout_started: Notify,
    condition_timeout_release: Notify,
    echo_value: AtomicBool,
    hold_execute: AtomicBool,
    execute_started: Notify,
    execute_release: Notify,
    omit_dispatch_metadata: AtomicBool,
    result_size: AtomicUsize,
    execute_answers: Answers,
    condition_answers: Answers,
    prepare_refusal: Mutex<Option<Value>>,
    /// The bridge's reason for not sending anything to the page.
    bridge_refusal: Mutex<Option<&'static str>>,
    /// The request that brings down the task of its run.
    panics_at: Mutex<Option<&'static str>>,
    requests: Mutex<Vec<Value>>,
    execute_request_ids: Mutex<Vec<String>>,
}
impl MockBackend {
    fn successful() -> Arc<Self> {
        Arc::new(Self {
            satisfied: AtomicBool::new(true),
            ..Self::default()
        })
    }
    async fn answer_execute(
        &self,
        answers: impl IntoIterator<Item = Value, IntoIter: Send + 'static>,
    ) {
        *self.execute_answers.lock().await = Some(Box::new(answers.into_iter()));
    }
    async fn answer_conditions(
        &self,
        answers: impl IntoIterator<Item = Value, IntoIter: Send + 'static>,
    ) {
        *self.condition_answers.lock().await = Some(Box::new(answers.into_iter()));
    }
}
async fn next_answer(answers: &Answers) -> Option<Value> {
    answers.lock().await.as_mut()?.next()
}
/// What the bridge says about a request that it had no time left to send, and
/// what the page says about one that it got too late.
fn no_time() -> [Value; 3] {
    [
        json!("Runtime preparation deadline expired"),
        json!(
            "execution_timeout: the page was too busy until the deadline; the script did not run"
        ),
        refused_with("deadline_expired"),
    ]
}
/// Gives an answer of the page, but one of `no_time` only when time runs out.
/// That is a little early: on its way to the page, the time left is rounded down
/// more than once.
async fn give(
    answer: Value,
    timeout_ms: u64,
    request_id: String,
) -> Result<Value, Box<ExecutionOutcome>> {
    if !no_time().contains(&answer) {
        return Ok(answer);
    }
    let end = Instant::now() + Duration::from_millis(timeout_ms.saturating_sub(3));
    let answer = match answer.as_str() {
        Some(reason) => Err(not_sent(request_id, reason)),
        None => Ok(answer),
    };
    // A timer alone could be as late as the answer is early.
    tokio::time::sleep(remaining(end).saturating_sub(Duration::from_millis(5))).await;
    while Instant::now() < end {
        tokio::task::yield_now().await;
    }
    answer
}
fn not_sent(request_id: String, reason: &str) -> Box<ExecutionOutcome> {
    let reason = reason.into();
    let refusal = crate::bridge::BridgeError::NotDispatched { request_id, reason };
    Box::new(crate::handlers::bridge_error_outcome(refusal))
}
impl Backend for MockBackend {
    fn call<'a>(
        &'a self,
        _window: &'a str,
        request: Value,
        timeout_ms: u64,
        request_id: String,
    ) -> BackendFuture<'a> {
        Box::pin(async move {
            self.requests.lock().await.push(request.clone());
            if let Some(reason) = *self.bridge_refusal.lock().await {
                return Err(not_sent(request_id, reason));
            }
            let command = request["cmd"].as_str().unwrap();
            if *self.panics_at.lock().await == Some(command) {
                panic!("Fixture panics");
            }
            match command {
                "prepare" => {
                    let prepare_number = self.prepares.fetch_add(1, Ordering::SeqCst) + 1;
                    if self.reject_prepare.swap(false, Ordering::SeqCst)
                        || self.reject_prepare_number.load(Ordering::SeqCst) == prepare_number
                    {
                        let refusal = self.prepare_refusal.lock().await.clone();
                        let refusal = refusal.unwrap_or_else(|| refused_with("not_actionable"));
                        return give(refusal, timeout_ms, request_id).await;
                    }
                    if self.prepare_past_deadline.load(Ordering::SeqCst) {
                        // Block inside a single poll until the step budget has passed, then
                        // succeed: the deadline lands exactly on the post-prepare boundary.
                        let budget = request["timeoutMs"].as_u64().unwrap();
                        std::thread::sleep(Duration::from_millis(budget + 20));
                    }
                    self.ready.store(true, Ordering::SeqCst);
                    let mut context = request["context"].clone();
                    context["pageEpoch"] = json!(1);
                    Ok(json!({"ok":true,"ready":true,"context":context}))
                }
                "execute" => {
                    assert!(
                        self.ready.load(Ordering::SeqCst),
                        "An action dispatched without observation ready"
                    );
                    let sent = request_id.clone();
                    self.execute_request_ids.lock().await.push(sent);
                    let answer = next_answer(&self.execute_answers).await;
                    let unsent = |v: &&Value| v.is_string() || v["dispatched"] == false;
                    if let Some(refusal) = answer.as_ref().filter(unsent) {
                        return give(refusal.clone(), timeout_ms, request_id).await;
                    }
                    self.dispatches.fetch_add(1, Ordering::SeqCst);
                    let writing = matches!(
                        request["step"]["op"].as_str(),
                        Some("click" | "fill" | "type" | "press")
                    );
                    if writing {
                        self.effects.fetch_add(1, Ordering::SeqCst);
                    }
                    self.execute_started.notify_one();
                    if self.hold_execute.load(Ordering::SeqCst) {
                        self.execute_release.notified().await;
                    }
                    if self.lose_response.swap(false, Ordering::SeqCst) {
                        return Err(Box::new(ExecutionOutcome::unknown(WorkflowError::new(
                            "outcome_unknown",
                            "executing",
                            "Fixture dropped result after dispatch",
                        ))));
                    }
                    if let Some(answer) = answer {
                        return Ok(answer);
                    }
                    let value = if self.result_size.load(Ordering::SeqCst) > 0 {
                        json!("x".repeat(self.result_size.load(Ordering::SeqCst)))
                    } else if self.echo_value.load(Ordering::SeqCst) {
                        request["step"]["value"]["literal"].clone()
                    } else {
                        json!("fixture-entity-001")
                    };
                    let mut result = json!({"ok":true,"dispatched":writing,"data":{"value":value},"effectScope":if writing{"ui_event_dispatch"}else{"none"}});
                    if self.omit_dispatch_metadata.load(Ordering::SeqCst) {
                        result.as_object_mut().unwrap().remove("dispatched");
                    }
                    Ok(result)
                }
                "condition" => {
                    self.conditions.fetch_add(1, Ordering::SeqCst);
                    if self.timeout_next_condition.swap(false, Ordering::SeqCst) {
                        assert!(
                            self.ready.load(Ordering::SeqCst),
                            "Timeout injected before observation readiness"
                        );
                        assert!(
                            !self.satisfied.load(Ordering::SeqCst),
                            "A satisfied condition cannot time out"
                        );
                        self.condition_timeout_started.notify_one();
                        self.condition_timeout_release.notified().await;
                        return Err(unread(WorkflowError::new(
                            "condition_timeout",
                            "waiting",
                            "Fixture condition timed out after observation readiness",
                        )));
                    }
                    if self.stall_condition.load(Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    if let Some(answer) = next_answer(&self.condition_answers).await {
                        return give(answer, timeout_ms, request_id).await;
                    }
                    Ok(
                        json!({"ok":true,"satisfied":self.satisfied.load(Ordering::SeqCst),"correlation":"state_only"}),
                    )
                }
                "cleanup" => {
                    self.cleanups.fetch_add(1, Ordering::SeqCst);
                    self.ready.store(false, Ordering::SeqCst);
                    Ok(json!({"ok":true}))
                }
                "evidence" => Ok(json!({"ok":true,"data":{"local":"fixture"}})),
                "tool" => Ok(json!({"ok":true,"dispatched":false,"data":{"status":"fixture"}})),
                other => panic!("Unexpected mock command {other}"),
            }
        })
    }
}

struct Fixture {
    directory: PathBuf,
    state: PluginState,
}
impl Fixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("connector-service-{}", uuid::Uuid::new_v4()));
        let state = PluginState::new(directory.join("logs")).unwrap();
        state.workflow.set_token(Some(PRINCIPAL.into()));
        Self { directory, state }
    }
    fn manager(&self) -> Arc<WorkflowService> {
        self.state.workflow.clone()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// A run and steps that have the time a slow disk needs for their records. A
/// test about a limit sets it.
fn parse(spec: &Value) -> WorkflowSpec {
    let mut spec = WorkflowSpec::parse(spec).unwrap();
    spec.deadline_ms = PLENTY;
    spec.defaults.step_timeout_ms = PLENTY;
    spec
}
fn click_spec(key: &str) -> WorkflowSpec {
    parse(
        &json!({"schemaVersion":1,"runKey":key,"steps":[{"id":"write","op":"click","target":{"by":"css","value":"button"}}]}),
    )
}
fn wait_spec(key: &str) -> WorkflowSpec {
    parse(
        &json!({"schemaVersion":1,"runKey":key,"steps":[{"id":"wait","op":"wait","condition":{"kind":"element","target":{"by":"css","value":".ready"},"state":"visible"}},{"id":"write","op":"click","target":{"by":"css","value":"button"}}]}),
    )
}
async fn settled(run: &Arc<Mutex<Run>>) -> Value {
    tokio::time::timeout(HANG, async {
        loop {
            {
                let entry = run.lock().await;
                if !entry.executing {
                    return entry.report.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("The run never settled")
}
fn actions(report: &Value) -> Vec<&str> {
    let actions = report["allowedNextActions"].as_array().unwrap();
    actions
        .iter()
        .map(|action| action.as_str().unwrap())
        .collect()
}
/// Nothing is isolated, and the next run gets through.
async fn assert_app_is_free(manager: &Arc<WorkflowService>, key: &str) {
    assert_eq!(manager.resources.quarantined(), 0);
    let next = manager
        .create(click_spec(key), PRINCIPAL, MockBackend::successful())
        .await
        .unwrap();
    assert_eq!(settled(&next).await["status"], "completed");
}
impl Fixture {
    async fn run(&self, spec: WorkflowSpec, backend: &Arc<MockBackend>) -> Value {
        let run = self
            .manager()
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        settled(&run).await
    }
    /// Runs into a limit, but not before the page was asked something.
    async fn run_out_of_time(
        &self,
        backend: &Arc<MockBackend>,
        spec: impl Fn(u64) -> WorkflowSpec,
    ) -> Value {
        for limit in LIMITS {
            let mut spec = spec(limit);
            spec.run_key = format!("limit-{limit}");
            let report = self.run(spec, backend).await;
            let requests = backend.requests.lock().await;
            let mut commands = requests.iter().map(|request| request["cmd"].as_str());
            if commands.any(|command| matches!(command, Some("execute" | "condition"))) {
                return report;
            }
        }
        panic!("No limit was long enough to ask the page");
    }
    /// The run that a report is about.
    async fn live(&self, report: &Value) -> Arc<Mutex<Run>> {
        let run_id = report["runId"].as_str().unwrap();
        self.manager().registry.lock().await.runs[run_id].clone()
    }
    /// Goes on with the run that `report` is about, on the page it started on.
    async fn resume(&self, report: &Value, intent: &str, backend: &Arc<MockBackend>) -> Value {
        let run = self.live(report).await;
        let mut args = continue_args(report);
        args["intent"] = json!(intent);
        resume_run(&self.manager(), &run, &args, backend.clone())
            .await
            .unwrap();
        settled(&run).await
    }
    /// A public operation, in an app without any window.
    async fn call(&self, operation: &str, mut args: Value) -> Result<Value, Value> {
        if operation != "workflow_capabilities" {
            args["authToken"] = json!(PRINCIPAL);
        }
        let (bridge, _page) = crate::bridge::test_queued_bridge().await;
        call(operation, &args, &bridge, None, &self.state).await
    }
    async fn get(&self, run_id: &Value) -> Value {
        self.call("workflow_get", json!({"runId":run_id}))
            .await
            .unwrap()
    }
    /// Ends the app and starts it again with the same files.
    async fn restart(&mut self) {
        let mut next = WorkflowService::new(self.state.workflow.directory.clone());
        next.app_instance_id = uuid::Uuid::new_v4().to_string();
        next.set_token(Some(PRINCIPAL.into()));
        let last = std::mem::replace(&mut self.state.workflow, Arc::new(next));
        tokio::time::timeout(HANG, async {
            while Arc::strong_count(&last) > 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("The service of the last start is still in use");
    }
    /// Ends the app in the middle of a click and starts it again.
    async fn crash_while_writing(&mut self, key: &'static str) -> Value {
        let app = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let backend = held_backend();
        let (manager, page) = (self.manager(), backend.clone());
        let run = app
            .spawn(async move { manager.create(click_spec(key), PRINCIPAL, page).await })
            .await
            .unwrap()
            .unwrap();
        backend.execute_started.notified().await;
        let run_id = run.lock().await.report["runId"].clone();
        drop(run);
        app.shutdown_background();
        self.restart().await;
        run_id
    }
}

/// A page whose handler for the click does not return until told to.
fn held_backend() -> Arc<MockBackend> {
    let backend = MockBackend::successful();
    backend.hold_execute.store(true, Ordering::SeqCst);
    backend
}
fn let_go(backend: &MockBackend) {
    backend.hold_execute.store(false, Ordering::SeqCst);
    backend.execute_release.notify_one();
}
fn refused_with(code: &str) -> Value {
    json!({"ok":false,"dispatched":false,"error":{"code":code,"stage":"locating","message":format!("Fixture says {code}")}})
}
fn saved() -> Option<connector_client::workflow::Condition> {
    let saved = json!({"kind":"element","target":{"by":"css","value":".saved"},"state":"visible"});
    Some(serde_json::from_value(saved).unwrap())
}

async fn saw_conditions(backend: &MockBackend) {
    tokio::time::timeout(HANG, async {
        while backend.conditions.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Condition was never observed");
}

async fn wait_for_injected_condition_timeout(backend: &MockBackend) {
    tokio::time::timeout(HANG, backend.condition_timeout_started.notified())
        .await
        .expect("Backend never reached the prepared condition-timeout gate");
}

#[tokio::test]
async fn concurrent_duplicate_submissions_dispatch_only_once() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        let (a, b) = tokio::join!(
            manager.create(click_spec("same"), PRINCIPAL, backend.clone()),
            manager.create(click_spec("same"), PRINCIPAL, backend.clone())
        );
        let a = a.unwrap();
        let b = b.unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let report = settled(&a).await;
        assert_eq!(report["status"], "completed");
        assert_eq!(report["goalStatus"], "not_requested");
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn duplicate_key_with_changed_inputs_cannot_create_new_effects() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        let run = manager
            .create(click_spec("conflict"), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        settled(&run).await;
        let mut changed = click_spec("conflict");
        changed.inputs.insert("new".into(), json!("value"));
        let error = match manager.create(changed, PRINCIPAL, backend.clone()).await {
            Err(error) => error,
            Ok(_) => panic!("Changed runKey reused"),
        };
        assert_eq!(error["code"], "run_key_conflict");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn deadline_failure_never_dispatches_later_write() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = Arc::new(MockBackend::default());
        // Exhaust the real run deadline in a deterministic phase: it is never the
        // run's turn, irrespective of journal or CI scheduling latency.
        let turn = manager.turn.acquire().await.unwrap();
        let deadline_ms = 80;
        let mut spec = wait_spec("deadline");
        spec.deadline_ms = deadline_ms;
        let run = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["status"], "failed");
        assert_eq!(report["reason"], "condition_timeout");
        assert!(run.lock().await.started.elapsed() >= Duration::from_millis(deadline_ms));
        assert_eq!(backend.prepares.load(Ordering::SeqCst), 0);
        assert_eq!(backend.conditions.load(Ordering::SeqCst), 0);
        assert_eq!(
            backend.cleanups.load(Ordering::SeqCst),
            0,
            "No observation was created while queued"
        );
        assert_eq!(report["mayHaveEffects"], false);
        assert_eq!(report["summary"]["completedSteps"], 0);
        drop(turn);
        tokio::task::yield_now().await;
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 0);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn condition_timeout_after_observation_ready_cleans_up_without_later_write() {
    let fixture = Fixture::new();
    // The condition gets no answer: only the deadline of the run can end it.
    let backend = Arc::new(MockBackend {
        stall_condition: AtomicBool::new(true),
        ..MockBackend::default()
    });
    let report = fixture
        .run_out_of_time(&backend, |limit| {
            let mut spec = wait_spec("prepared-timeout");
            spec.deadline_ms = limit;
            spec
        })
        .await;
    assert!(fixture.live(&report).await.lock().await.expired());
    assert_eq!(report["reason"], "condition_timeout");
    assert_eq!(report["blockedOutcome"]["effect"], "none");
    assert!(!backend.ready.load(Ordering::SeqCst));
    assert_eq!(backend.dispatches.load(Ordering::SeqCst), 0);
    assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
    let requests = backend.requests.lock().await;
    let condition = requests.iter().find(|r| r["cmd"] == "condition").unwrap();
    let observed: Vec<_> = requests
        .iter()
        .filter(|r| r["observationId"] == condition["observationId"])
        .map(|r| r["cmd"].as_str().unwrap())
        .collect();
    assert_eq!(observed, ["prepare", "condition", "evidence", "cleanup"]);
}

#[tokio::test]
async fn stalled_condition_is_bounded_by_the_run_deadline() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = Arc::new(MockBackend {
            stall_condition: AtomicBool::new(true),
            ..MockBackend::default()
        });
        let mut spec = wait_spec("stalled");
        spec.deadline_ms = 80;
        let run = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let report = settled(&run).await;
        // Durable journal acknowledgements and scheduling consume part of this budget,
        // so the deadline may land in the queue, preparation, the pre-dispatch boundary,
        // or the stalled condition. Each of those boundaries must report the expiry
        // the same way and never reach the later write.
        assert_eq!(report["reason"], "condition_timeout");
        assert!(run.lock().await.started.elapsed() >= Duration::from_millis(80));
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 0);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
        if backend.prepares.load(Ordering::SeqCst) > 0 {
            assert!(
                backend.cleanups.load(Ordering::SeqCst) > 0,
                "A prepared observation must be cleaned up at the deadline"
            );
        }
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn expired_step_budget_at_prepare_boundary_is_a_timeout_not_a_cancellation() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.prepare_past_deadline.store(true, Ordering::SeqCst);
        let mut spec = click_spec("prepare-boundary");
        spec.steps[0].timeout_ms = Some(100);
        let run = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(backend.prepares.load(Ordering::SeqCst), 1);
        // Only this step is out of time. Nothing was sent, and the run has time left.
        assert_eq!(report["status"], "paused");
        assert_eq!(report["reason"], "condition_timeout");
        assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
        assert_eq!(actions(&report), ["get", "continue", "cancel"]);
        assert_eq!(backend.cleanups.load(Ordering::SeqCst), 1);
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 0);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
        assert_eq!(report["mayHaveEffects"], false);
    })
    .await
    .expect("Prepare boundary timeout exceeded test timeout");
}

#[tokio::test]
async fn cancelling_wait_cleans_observation_and_blocks_later_dispatch() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = Arc::new(MockBackend::default());
        let run = manager
            .create(wait_spec("cancel"), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        saw_conditions(&backend).await;
        let run_id = run.lock().await.report["runId"].clone();
        let bridge = Bridge::start().unwrap();
        call(
            "workflow_cancel",
            &json!({"authToken":PRINCIPAL,"runId":run_id}),
            &bridge,
            None,
            &fixture.state,
        )
        .await
        .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["status"], "cancelled");
        assert_eq!(report["cancellation"]["rollback"], false);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
        assert!(backend.cleanups.load(Ordering::SeqCst) > 0);
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn unknown_write_is_not_replayed_by_resubmission_or_reconciliation() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.lose_response.store(true, Ordering::SeqCst);
        let mut spec = click_spec("unknown");
        spec.steps[0].expect = Some(
            serde_json::from_value(
                json!({"kind":"element","target":{"by":"css","value":".saved"},"state":"visible"}),
            )
            .unwrap(),
        );
        let run = manager
            .create(spec.clone(), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let before = settled(&run).await;
        assert_eq!(before["blockedOutcome"]["execution"], "outcome_unknown");
        assert_eq!(before["blockedOutcome"]["effect"], "possible");
        assert!(manager.resources.quarantined() > 0);
        let duplicate = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&run, &duplicate));
        reconcile(&manager, &run, &*backend).await.unwrap();
        let after = run.lock().await.report.clone();
        assert_eq!(after["lateOutcome"]["verification"], "passed");
        assert_eq!(after["lateOutcome"]["originalActionReplayed"], false);
        assert_eq!(after["originalTestVerdict"], before["originalTestVerdict"]);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        assert!(manager.resources.quarantined() > 0);
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn resume_rejects_stale_checkpoint_and_unknown_dispatch() {
    tokio::time::timeout(HANG,async {

    let fixture = Fixture::new();
    let manager = fixture.manager();
    let backend = MockBackend::successful();
    backend.lose_response.store(true, Ordering::SeqCst);
    let run = manager
        .create(click_spec("cas"), PRINCIPAL, backend.clone())
        .await
        .unwrap();
    let report = settled(&run).await;
    let bridge = Bridge::start().unwrap();
    let mut args = json!({"authToken":PRINCIPAL,"runId":report["runId"],"expectedRevision":0,"checkpointId":report["checkpointId"],"intent":"continue"});
    let error = call("workflow_resume", &args, &bridge, None, &fixture.state)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "stale_checkpoint");
    args["expectedRevision"] = report["revision"].clone();
    let error = call("workflow_resume", &args, &bridge, None, &fixture.state)
        .await
        .unwrap_err();
    assert_eq!(error["code"], "resume_not_safe");
    assert_eq!(backend.effects.load(Ordering::SeqCst), 1);

    }).await.expect("Service contract test hangs");
}

#[tokio::test]
async fn full_example_resolves_entity_bindings_and_goal_locally() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/workflow/create-task.json");
        if !path.exists() {
            return;
        } // Published crates omit repository examples.
        let raw: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let run = manager
            .create(parse(&raw), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["status"], "completed");
        assert_eq!(report["goalStatus"], "passed");
        assert_eq!(report["summary"]["completedSteps"], 4);
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 4);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 3);
        let requests = backend.requests.lock().await;
        let goal = requests
            .iter()
            .find(|r| {
                r["cmd"] == "condition"
                    && r["condition"]["target"]["entity"]["attribute"] == "data-task-id"
            })
            .unwrap();
        assert_eq!(
            goal["condition"]["target"]["entity"]["value"]["literal"],
            "fixture-entity-001"
        );
        let fill = requests
            .iter()
            .find(|r| r["cmd"] == "execute" && r["step"]["id"] == "fillName")
            .unwrap();
        assert_eq!(fill["step"]["value"]["literal"], raw["inputs"]["taskName"]);
    })
    .await
    .expect("Service contract test hangs");
}

#[tokio::test]
async fn journal_restart_preserves_dedup_and_never_replays_unknown_writes() {
    let mut fixture = Fixture::new();
    let backend = MockBackend::successful();
    backend.lose_response.store(true, Ordering::SeqCst);
    let old = fixture.run(click_spec("restart"), &backend).await;
    assert_eq!(old["blockedOutcome"]["execution"], "outcome_unknown");
    fixture.restart().await;
    let duplicate = fixture.run(click_spec("restart"), &backend).await;
    assert_eq!(duplicate["runId"], old["runId"]);
    assert_eq!(duplicate["status"], "interrupted");
    assert_eq!(duplicate["reason"], "app_instance_changed");
    assert_eq!(duplicate["blockedOutcome"]["execution"], "outcome_unknown");
    assert_eq!(actions(&duplicate), ["get"]);
    assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    // The write ended with the process that it ran in.
    let shown = fixture.get(&old["runId"]).await;
    assert_eq!(shown["resourceIsolation"], "released");
    assert_app_is_free(&fixture.manager(), "after-restart").await;
}

#[tokio::test]
async fn invalid_run_wait_budget_rejects_before_registering_a_run() {
    tokio::time::timeout(HANG,async {

    let fixture=Fixture::new();let bridge=Bridge::start().unwrap();
    let args=json!({"authToken":PRINCIPAL,"spec":serde_json::to_value(click_spec("bad-wait-budget")).unwrap(),"waitMs":30001});
    let error=call("workflow_run",&args,&bridge,None,&fixture.state).await.unwrap_err();
    assert_eq!(error["code"],"invalid_spec");
    assert!(fixture.state.workflow.registry.lock().await.runs.is_empty(),"Malformed run arguments created execution state before validation");

    }).await.expect("Service contract test hangs");
}

#[tokio::test]
async fn literal_input_secrets_are_redacted_without_corrupting_status_fields() {
    tokio::time::timeout(HANG,async{
        let fixture=Fixture::new();let manager=fixture.manager();let backend=MockBackend::successful();backend.echo_value.store(true,Ordering::SeqCst);
        let secret="fixture-private-password-fb29a";
        let spec=parse(&json!({"schemaVersion":1,"runKey":"redaction","inputs":{"statusCollision":"completed"},"steps":[{"id":"fill","op":"fill","target":{"by":"css","value":"input"},"value":secret}]}));
        let run=manager.create(spec,PRINCIPAL,backend).await.unwrap();let report=settled(&run).await;
        let bridge=Bridge::start().unwrap();
        let public=call("workflow_get",&json!({"authToken":PRINCIPAL,"runId":report["runId"]}),&bridge,None,&fixture.state).await.unwrap();
        assert_eq!(public["status"],"completed");
        assert_eq!(public["steps"][0]["outcome"]["execution"],"completed");
        assert!(!public.to_string().contains(secret));
        let journal=std::fs::read_to_string(manager.directory.join("events.jsonl")).unwrap();
        assert!(!journal.contains(secret));assert!(!journal.contains(PRINCIPAL));
    }).await.expect("Redaction contract exceeded test timeout");
}

#[tokio::test]
async fn journal_intent_failure_stops_before_any_business_dispatch() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        // The disk is full when the intent of the click is to be recorded.
        let journal = manager.store().await.unwrap();
        journal.inject_faults([0, 0, 0, 1]);
        let run = manager
            .create(click_spec("journal-failure"), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["reason"], "persistence_unavailable");
        assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
        assert_eq!(report["mayHaveEffects"], false);
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 0);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
        // The journal is opened again for the next record, so the run can go on.
        assert!(report.get("persistenceWarning").is_none());
        resume_run(&manager, &run, &continue_args(&report), backend.clone())
            .await
            .unwrap();
        assert_eq!(settled(&run).await["status"], "completed");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Journal contract exceeded test timeout");
}

fn continue_args(report: &Value) -> Value {
    json!({"intent":"continue","expectedRevision":report["revision"],"checkpointId":report["checkpointId"]})
}

#[tokio::test]
async fn concurrent_continue_uses_one_checkpoint_and_dispatches_once() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.reject_prepare.store(true, Ordering::SeqCst);
        let run = manager
            .create(click_spec("continue-cas"), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let paused = settled(&run).await;
        assert_eq!(paused["blockedOutcome"]["execution"], "not_dispatched");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
        let args = continue_args(&paused);
        let (a, b) = tokio::join!(
            resume_run(&manager, &run, &args, backend.clone()),
            resume_run(&manager, &run, &args, backend.clone())
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let loser = a.err().or_else(|| b.err()).unwrap();
        assert_eq!(loser["code"], "stale_checkpoint");
        let report = settled(&run).await;
        assert_eq!(report["status"], "completed");
        assert_eq!(report["recoveryOccurred"], true);
        assert_eq!(report["originalTestVerdict"], "failed");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Continue CAS exceeded test timeout");
}

fn two_step_spec(key: &str) -> WorkflowSpec {
    parse(&json!({"schemaVersion":1,"runKey":key,"steps":[
        {"id":"first","op":"click","target":{"by":"css","value":".first"},"expect":{"kind":"element","target":{"by":"css","value":".first-result"},"state":"visible"}},
        {"id":"second","op":"click","target":{"by":"css","value":".second"}}
    ]}))
}

#[tokio::test]
async fn continuing_partial_run_revalidates_without_replaying_completed_step() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.reject_prepare_number.store(2, Ordering::SeqCst);
        let run = manager
            .create(
                two_step_spec("partial-continue"),
                PRINCIPAL,
                backend.clone(),
            )
            .await
            .unwrap();
        let paused = settled(&run).await;
        assert_eq!(paused["summary"]["completedSteps"], 1);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        let conditions_before = backend.conditions.load(Ordering::SeqCst);
        resume_run(&manager, &run, &continue_args(&paused), backend.clone())
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["status"], "completed");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 2);
        assert!(
            backend.conditions.load(Ordering::SeqCst) > conditions_before,
            "Prior required state was not revalidated before continuation"
        );
        let requests = backend.requests.lock().await;
        assert_eq!(
            requests
                .iter()
                .filter(|r| r["cmd"] == "execute" && r["step"]["id"] == "first")
                .count(),
            1
        );
    })
    .await
    .expect("Partial continue exceeded test timeout");
}

#[tokio::test]
async fn revalidation_that_exhausts_the_run_deadline_is_a_timeout_not_a_paused_precondition() {
    let fixture = Fixture::new();
    // The page is ready just after the deadline, or time runs out just before it.
    let refusals = [None].into_iter().chain(no_time().map(Some));
    for (n, refusal) in refusals.enumerate() {
        let mut limits = LIMITS.into_iter();
        let (report, backend) = loop {
            let limit = limits.next().expect("No limit was long enough");
            let backend = MockBackend::successful();
            backend.reject_prepare_number.store(2, Ordering::SeqCst);
            let mut spec = two_step_spec(&format!("{n}-{limit}"));
            // Only the run deadline bounds revalidation here.
            spec.defaults.locator_timeout_ms = PLENTY;
            let paused = fixture.run(spec, &backend).await;
            assert_eq!(paused["status"], "paused");
            assert_eq!(paused["summary"]["completedSteps"], 1);
            // The revalidation prepare consumes the whole remaining run budget, so the
            // boundary check runs exactly at expiry with nothing learned about the page.
            if refusal.is_some() {
                backend.reject_prepare_number.store(3, Ordering::SeqCst);
                *backend.prepare_refusal.lock().await = refusal.clone();
            } else {
                backend.prepare_past_deadline.store(true, Ordering::SeqCst);
            }
            fixture.live(&paused).await.lock().await.started =
                Instant::now() - Duration::from_millis(PLENTY - limit);
            let report = fixture.resume(&paused, "continue", &backend).await;
            if backend.prepares.load(Ordering::SeqCst) == 3 {
                break (report, backend);
            }
        };
        assert_eq!(report["status"], "failed", "{refusal:?}");
        assert_eq!(report["reason"], "condition_timeout", "{refusal:?}");
        assert_eq!(
            actions(&report),
            ["get"],
            "An expired run must not advertise continue"
        );
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn cancelling_revalidation_cancels_instead_of_pausing() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.reject_prepare_number.store(2, Ordering::SeqCst);
        let spec = two_step_spec("revalidation-cancel");
        let run = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let paused = settled(&run).await;
        assert_eq!(paused["status"], "paused");
        backend.satisfied.store(false, Ordering::SeqCst);
        backend.timeout_next_condition.store(true, Ordering::SeqCst);
        resume_run(&manager, &run, &continue_args(&paused), backend.clone())
            .await
            .unwrap();
        wait_for_injected_condition_timeout(&backend).await;
        let run_id = run.lock().await.report["runId"].clone();
        let bridge = Bridge::start().unwrap();
        call(
            "workflow_cancel",
            &json!({"authToken":PRINCIPAL,"runId":run_id}),
            &bridge,
            None,
            &fixture.state,
        )
        .await
        .unwrap();
        backend.condition_timeout_release.notify_one();
        let report = settled(&run).await;
        assert_eq!(report["status"], "cancelled");
        assert_eq!(report["reason"], "cancel_requested");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Revalidation cancel exceeded test timeout");
}

#[tokio::test]
async fn changed_prior_expectation_blocks_resumed_write() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.reject_prepare_number.store(2, Ordering::SeqCst);
        // The backend obstruction fixes the pause at the second preparation.
        let spec = two_step_spec("changed-prior");
        let run = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let paused = settled(&run).await;
        assert_eq!(paused["summary"]["completedSteps"], 1);
        assert_eq!(paused["status"], "paused");
        assert_eq!(paused["reason"], "not_actionable");
        assert_eq!(paused["blockedOutcome"]["execution"], "not_dispatched");
        assert!(paused["checkpointId"].is_string());
        assert_eq!(backend.prepares.load(Ordering::SeqCst), 2);
        {
            let requests = backend.requests.lock().await;
            assert_eq!(
                requests.iter().rfind(|r| r["cmd"] == "prepare").unwrap()["step"]["id"],
                "second"
            );
        }
        let conditions_before = backend.conditions.load(Ordering::SeqCst);
        backend.satisfied.store(false, Ordering::SeqCst);
        backend.timeout_next_condition.store(true, Ordering::SeqCst);
        resume_run(&manager, &run, &continue_args(&paused), backend.clone())
            .await
            .unwrap();
        wait_for_injected_condition_timeout(&backend).await;
        assert_eq!(
            backend.conditions.load(Ordering::SeqCst),
            conditions_before + 1
        );
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        {
            let requests = backend.requests.lock().await;
            let checked = requests.iter().rfind(|r| r["cmd"] == "condition").unwrap();
            assert_eq!(
                checked["condition"]["target"]["value"],
                json!({"literal":".first-result"})
            );
        }
        backend.condition_timeout_release.notify_one();
        let report = settled(&run).await;
        assert_ne!(report["status"], "completed");
        assert_eq!(report["reason"], "precondition_failed");
        assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        let requests = backend.requests.lock().await;
        assert!(
            !requests
                .iter()
                .any(|r| r["cmd"] == "execute" && r["step"]["id"] == "second")
        );
    })
    .await
    .expect("Changed precondition exceeded test timeout");
}

#[tokio::test]
async fn verification_failure_keeps_effect_and_blocks_successor() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = Arc::new(MockBackend::default());
        // The postcondition times out through the backend gate, not through the run
        // deadline, so durable checkpoint latency before dispatch cannot change the phase.
        backend.timeout_next_condition.store(true, Ordering::SeqCst);
        let spec = two_step_spec("postcondition");
        let run = manager
            .create(spec, PRINCIPAL, backend.clone())
            .await
            .unwrap();
        wait_for_injected_condition_timeout(&backend).await;
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
        backend.condition_timeout_release.notify_one();
        let report = settled(&run).await;
        assert_eq!(report["blockedOutcome"]["execution"], "completed");
        assert_eq!(report["blockedOutcome"]["verification"], "failed");
        assert_eq!(report["blockedOutcome"]["effect"], "confirmed");
        assert_eq!(report["reason"], "postcondition_failed");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
        assert_app_is_free(&manager, "after-failed-postcondition").await;
    })
    .await
    .expect("Verification failure exceeded test timeout");
}

#[tokio::test]
async fn cancel_during_dispatched_write_waits_for_outcome_without_replaying() {
    tokio::time::timeout(HANG,async{
        let fixture=Fixture::new();let manager=fixture.manager();let backend=MockBackend::successful();backend.hold_execute.store(true,Ordering::SeqCst);
        let spec=parse(&json!({"schemaVersion":1,"runKey":"cancel-dispatched","steps":[{"id":"write","op":"click","target":{"by":"css","value":"button"}},{"id":"later","op":"press","key":"Enter"}]}));
        let run=manager.create(spec,PRINCIPAL,backend.clone()).await.unwrap();backend.execute_started.notified().await;
        let id=run.lock().await.report["runId"].clone();let bridge=Bridge::start().unwrap();
        let cancelling=call("workflow_cancel",&json!({"authToken":PRINCIPAL,"runId":id}),&bridge,None,&fixture.state).await.unwrap();
        assert_eq!(cancelling["status"],"cancelling");assert_eq!(cancelling["cancellation"]["inFlight"],true);
        backend.execute_release.notify_one();
        let report=settled(&run).await;assert_eq!(report["status"],"cancelled");assert_eq!(report["cancellation"]["rollback"],false);
        assert_eq!(backend.effects.load(Ordering::SeqCst),1);assert_eq!(backend.dispatches.load(Ordering::SeqCst),1);
    }).await.expect("Cancel dispatched write exceeded test timeout");
}

#[tokio::test]
async fn unknown_write_quarantines_conflicting_new_run() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.lose_response.store(true, Ordering::SeqCst);
        let unknown = manager
            .create(click_spec("unknown-lock"), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        settled(&unknown).await;
        let conflict = manager
            .create(click_spec("conflicting-run"), PRINCIPAL, backend.clone())
            .await
            .unwrap();
        let report = settled(&conflict).await;
        assert_eq!(report["reason"], "resource_busy");
        assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Unknown quarantine exceeded test timeout");
}

#[tokio::test]
async fn success_without_dispatch_metadata_is_unknown_and_never_replayed() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let manager = fixture.manager();
        let backend = MockBackend::successful();
        backend.omit_dispatch_metadata.store(true, Ordering::SeqCst);
        let run = manager
            .create(
                click_spec("missing-dispatch-meta"),
                PRINCIPAL,
                backend.clone(),
            )
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["blockedOutcome"]["execution"], "outcome_unknown");
        assert_eq!(report["blockedOutcome"]["effect"], "possible");
        assert!(manager.resources.quarantined() > 0);
        let error = resume_run(&manager, &run, &continue_args(&report), backend.clone())
            .await
            .unwrap_err();
        assert_eq!(error["code"], "resume_not_safe");
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
        assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    })
    .await
    .expect("Missing dispatch metadata exceeded test timeout");
}

#[tokio::test]
async fn exhausted_host_memory_rejects_run_before_registration_or_dispatch() {
    tokio::time::timeout(HANG, async {
        let fixture = Fixture::new();
        let mut service = WorkflowService::new(fixture.directory.join("tiny-budget"));
        service.memory = super::super::budget::MemoryBudget::new(1);
        let manager = Arc::new(service);
        let backend = MockBackend::successful();
        let error = match manager
            .create(click_spec("memory-full"), PRINCIPAL, backend.clone())
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("Run exceeded host retention memory budget"),
        };
        assert_eq!(error["code"], "resource_busy");
        assert!(manager.registry.lock().await.runs.is_empty());
        assert_eq!(backend.effects.load(Ordering::SeqCst), 0);
        assert_eq!(manager.memory.used_bytes(), 0);
    })
    .await
    .expect("Memory admission exceeded test timeout");
}

#[tokio::test]
async fn retention_failure_preserves_completed_effect_and_blocks_later_dispatch() {
    tokio::time::timeout(HANG,async{
        let fixture=Fixture::new();let mut service=WorkflowService::new(fixture.directory.join("result-budget"));
        service.memory=super::super::budget::MemoryBudget::new(256*1024);
        let manager=Arc::new(service);let backend=MockBackend::successful();backend.result_size.store(128*1024,Ordering::SeqCst);
        let spec=parse(&json!({"schemaVersion":1,"runKey":"large-result","steps":[{"id":"write","op":"click","target":{"by":"css","value":"button"}},{"id":"later","op":"press","key":"Enter"}]}));
        let run=manager.create(spec,PRINCIPAL,backend.clone()).await.unwrap();let report=settled(&run).await;
        assert_eq!(report["blockedOutcome"]["execution"],"completed");assert_eq!(report["blockedOutcome"]["effect"],"confirmed");
        assert_eq!(report["blockedOutcome"]["error"]["code"],"capture_incomplete");assert_eq!(report["blockedOutcome"]["data"],Value::Null);
        assert_eq!(report["blockedOutcome"]["coverage"]["truncated"],true);
        assert_eq!(backend.effects.load(Ordering::SeqCst),1);assert_eq!(backend.dispatches.load(Ordering::SeqCst),1);
        assert!(manager.memory.used_bytes()<=manager.memory.limit_bytes());
    }).await.expect("Result retention exceeded test timeout");
}

#[tokio::test]
async fn evidence_paging_roundtrips_utf8_with_bounded_responses() {
    tokio::time::timeout(HANG,async{
        let fixture=Fixture::new();let manager=fixture.manager();let backend=MockBackend::successful();
        let mut spec=click_spec("evidence-pages");spec.evidence.max_inline_bytes=1024;
        let run=manager.create(spec,PRINCIPAL,backend).await.unwrap();let report=settled(&run).await;
        let details="α中🦀".repeat(120);let evidence_id="unicode-evidence";
        {let mut entry=run.lock().await;entry.evidence.insert(evidence_id.into(),json!({"captureKind":"scoped_snapshot","details":details}));entry.report["evidenceRefs"].as_array_mut().unwrap().push(json!(evidence_id));}
        let bridge=Bridge::start().unwrap();let mut offset=0;let mut collected=String::new();let mut pages=0;
        loop {
            let page=call("workflow_get",&json!({"authToken":PRINCIPAL,"runId":report["runId"],"evidenceId":evidence_id,"offset":offset}),&bridge,None,&fixture.state).await.unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len()<=1024);assert_eq!(page["evidencePage"]["offset"],offset);
            let content=page["evidencePage"]["content"].as_str().unwrap();assert!(!content.is_empty());collected.push_str(content);pages+=1;
            match page["evidencePage"]["nextOffset"].as_u64(){Some(next)=>{assert!(next>offset);offset=next;},None=>{assert_eq!(page["evidencePage"]["totalBytes"],collected.len());break;}}
            assert!(pages<100,"Paging did not make bounded progress");
        }
        assert!(pages>1);
        let decoded:Value=serde_json::from_str(&collected).unwrap();assert_eq!(decoded["details"],details);
        let invalid_boundary=collected.find('🦀').unwrap()+1;
        for invalid in [invalid_boundary,collected.len()+1] {
            let error=call("workflow_get",&json!({"authToken":PRINCIPAL,"runId":report["runId"],"evidenceId":evidence_id,"offset":invalid}),&bridge,None,&fixture.state).await.unwrap_err();assert_eq!(error["code"],"invalid_spec");
        }
        let error=call("workflow_get",&json!({"authToken":PRINCIPAL,"runId":report["runId"],"offset":0}),&bridge,None,&fixture.state).await.unwrap_err();assert_eq!(error["code"],"invalid_spec");
    }).await.expect("Evidence paging exceeded test timeout");
}

#[tokio::test]
async fn a_definite_failure_after_dispatch_isolates_nothing() {
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    backend
        .answer_execute([json!({"ok":false,"dispatched":true,"error":{"code":"execution_failed","stage":"executing","message":"The handler threw"}})])
        .await;
    let report = fixture.run(click_spec("threw"), &backend).await;
    assert_eq!(report["status"], "paused");
    assert_eq!(report["reason"], "execution_failed");
    assert_eq!(report["blockedOutcome"]["execution"], "failed");
    assert_eq!(report["blockedOutcome"]["effect"], "possible");
    assert_eq!(report["mayHaveEffects"], true);
    assert!(report.get("resourceIsolation").is_none());
    assert_app_is_free(&fixture.manager(), "after-throw").await;
}

#[tokio::test]
async fn an_unknown_write_is_isolated_until_its_late_answer() {
    use super::super::resources::LateOutcome;
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let backend = MockBackend::successful();
    backend.lose_response.store(true, Ordering::SeqCst);
    let unknown = fixture.run(click_spec("unanswered"), &backend).await;
    let request_id = unknown["blockedOutcome"]["dispatch"]["requestId"].clone();
    // The bridge settles a late answer under the ID it was given for the click.
    assert_eq!(
        json!(*backend.execute_request_ids.lock().await),
        json!([request_id])
    );
    assert_eq!(unknown["resourceIsolation"], "quarantined");
    let shown = fixture.get(&unknown["runId"]).await;
    assert_eq!(shown["resourceIsolation"], "quarantined");

    let next = MockBackend::successful();
    let blocked = fixture.run(click_spec("blocked"), &next).await;
    assert_eq!(blocked["status"], "paused");
    assert_eq!(blocked["reason"], "resource_busy");
    let quarantines = &blocked["blockedOutcome"]["data"]["quarantines"];
    assert_eq!(quarantines[0]["requestId"], request_id);
    assert_eq!(next.prepares.load(Ordering::SeqCst), 0);

    let request_id = request_id.as_str().unwrap();
    assert!(
        manager
            .resources
            .settle_late(request_id, LateOutcome::Succeeded)
    );
    let shown = fixture.get(&unknown["runId"]).await;
    assert_eq!(shown["resourceIsolation"], "released");
    let report = fixture.resume(&blocked, "continue", &next).await;
    assert_eq!(report["status"], "completed");
    assert_eq!(next.effects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_run_cut_off_by_the_end_of_the_app_stays_readable_and_isolates_nothing() {
    let mut fixture = Fixture::new();
    let run_id = fixture.crash_while_writing("cut-off").await;
    let report = fixture.get(&run_id).await;
    assert_eq!(report["status"], "interrupted");
    assert_eq!(report["reason"], "app_instance_changed");
    assert_eq!(report["mayHaveEffects"], true);
    assert_eq!(report["blockedStep"], "write");
    let refused = fixture
        .call("workflow_cancel", json!({"runId":run_id}))
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "app_instance_changed");
    assert_app_is_free(&fixture.manager(), "after-restart").await;
}

#[tokio::test]
async fn a_journal_in_use_is_named_and_asked_for_again_with_the_next_call() {
    let fixture = Fixture::new();
    let directory = fixture.manager().directory.clone();
    let owner = Journal::open(&directory).unwrap();
    let args = json!({"spec":click_spec("locked"),"waitMs":30000});
    let refused = fixture
        .call("workflow_run", args.clone())
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "persistence_unavailable");
    assert_eq!(refused["path"], json!(directory));
    assert_eq!(refused["retryableBeforeDispatch"], true);
    let message = refused["message"].as_str().unwrap();
    let lock = directory.join("owner.lock");
    assert!(message.contains(lock.to_str().unwrap()), "{message}");
    let owner_pid = format!("process {}", std::process::id());
    assert!(message.contains(&owner_pid), "{message}");
    drop(owner);
    let report = fixture.call("workflow_run", args).await.unwrap();
    // This app has no window, which is as far as a run gets here.
    assert_eq!(report["reason"], "window_not_ready");
}

#[tokio::test]
async fn a_damaged_journal_is_reported_and_stops_nobody() {
    let mut fixture = Fixture::new();
    let backend = MockBackend::successful();
    let before = fixture.run(click_spec("before"), &backend).await;
    fixture.restart().await;
    let directory = fixture.manager().directory.clone();
    let mut journal = std::fs::OpenOptions::new()
        .append(true)
        .open(directory.join("events.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut journal, b"{\"runId\":\"cut sho").unwrap();
    // "events" is an input here: its value must not hide what the notice says.
    let mut spec = click_spec("after");
    spec.inputs.insert("name".into(), json!("events"));
    let report = fixture
        .call("workflow_run", json!({"spec":spec,"waitMs":0}))
        .await
        .unwrap();
    let notice = report["warnings"][0].as_str().unwrap();
    let kept = std::fs::read_dir(&directory).unwrap().find_map(|entry| {
        let path = entry.unwrap().path();
        let name = path.file_name()?.to_str()?;
        name.starts_with("events.damaged-").then_some(path)
    });
    let kept = kept.unwrap();
    assert!(notice.contains(kept.to_str().unwrap()), "{notice}");
    let capabilities = fixture
        .call("workflow_capabilities", json!({}))
        .await
        .unwrap();
    assert_eq!(capabilities["journal"]["notices"], json!([notice]));
    let history = fixture.get(&before["runId"]).await;
    assert_eq!(history["status"], "completed");

    // A restart forgets the notice, but the files with old records are there.
    std::fs::write(directory.join("events.old.jsonl"), "").unwrap();
    std::fs::write(directory.join("events.old.tmp"), "").unwrap();
    fixture.restart().await;
    let missing = fixture
        .call("workflow_get", json!({"runId":"lost"}))
        .await
        .unwrap_err();
    assert_eq!(missing["code"], "run_not_found");
    let copies = [kept, directory.join("events.old.jsonl")];
    let copies = copies.map(|path| path.display().to_string()).join(", ");
    let message = missing["message"].as_str().unwrap();
    assert!(message.ends_with(&copies), "{message}");
}

#[tokio::test]
async fn a_damaged_record_makes_no_other_run_unknown() {
    let mut fixture = Fixture::new();
    let backend = MockBackend::successful();
    fixture.run(click_spec("one"), &backend).await;
    let two = fixture.run(click_spec("two"), &backend).await;
    fixture.restart().await;
    let path = fixture.manager().directory.join("events.jsonl");
    let mut journal = std::fs::read(&path).unwrap();
    journal[1] = b'?';
    std::fs::write(&path, journal).unwrap();
    let again = fixture.run(click_spec("two"), &backend).await;
    assert_eq!(again["runId"], two["runId"]);
    assert_eq!(again["status"], "completed");
    assert_eq!(backend.effects.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_broken_journal_refuses_new_runs_but_shows_and_cancels_the_ones_there_are() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let backend = MockBackend::successful();
    backend.reject_prepare.store(true, Ordering::SeqCst);
    let paused = fixture.run(click_spec("paused"), &backend).await;
    // The disk fails, and then there is no directory to open the journal in.
    manager.store().await.unwrap().inject_faults([1]);
    let away = fixture.directory.join("away");
    std::fs::rename(&manager.directory, &away).unwrap();
    std::fs::write(&manager.directory, "").unwrap();
    let path = manager.directory.to_str().unwrap();

    let run = json!({"runId":paused["runId"]});
    let cancelled = fixture.call("workflow_cancel", run).await.unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    let warning = cancelled["persistenceWarning"].as_str().unwrap();
    assert!(warning.contains(path), "{warning}");
    assert_eq!(fixture.get(&paused["runId"]).await["status"], "cancelled");
    let refused = fixture
        .call("workflow_run", json!({"spec":click_spec("new")}))
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "persistence_unavailable");
    assert!(refused["message"].as_str().unwrap().contains(path));
    // Memory has the only record of the cancellation.
    assert!(!manager.registry.lock().await.evict());

    std::fs::remove_file(&manager.directory).unwrap();
    std::fs::rename(&away, &manager.directory).unwrap();
    assert_app_is_free(&manager, "new").await;
}

#[tokio::test]
async fn a_run_whose_creation_was_not_recorded_leaves_its_key_free() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let backend = MockBackend::successful();
    // First nothing reaches the disk, then a record that nobody confirms.
    for fault in [1, 3] {
        manager.store().await.unwrap().inject_faults([fault]);
        let created = manager
            .create(click_spec("unrecorded"), PRINCIPAL, backend.clone())
            .await;
        let Err(refused) = created else {
            panic!("A run started without a record of its creation");
        };
        assert_eq!(refused["code"], "persistence_unavailable");
        assert!(manager.registry.lock().await.runs.is_empty());
        assert_eq!(manager.memory.used_bytes(), 0);
    }
    let report = fixture.run(click_spec("unrecorded"), &backend).await;
    assert_eq!(report["status"], "completed");
    assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_result_that_cannot_be_recorded_is_shown_with_the_cause() {
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    let journal = fixture.manager().store().await.unwrap();
    journal.inject_faults([0, 0, 0, 0, 1]);
    let report = fixture.run(click_spec("unrecorded-result"), &backend).await;
    assert_eq!(report["status"], "paused");
    assert_eq!(report["reason"], "persistence_unavailable");
    let outcome = &report["blockedOutcome"];
    assert_eq!(outcome["execution"], "completed");
    assert_eq!(outcome["effect"], "confirmed");
    assert_eq!(outcome["data"]["value"], "fixture-entity-001");
    let message = outcome["error"]["message"].as_str().unwrap();
    assert!(message.contains("events.jsonl"), "{message}");
    assert_eq!(fixture.manager().resources.quarantined(), 0);
}

#[tokio::test]
async fn what_the_page_cannot_answer_yet_is_asked_again() {
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    let not_yet = ["ambiguous_target", "semantic_budget_exceeded"];
    backend.answer_execute(not_yet.map(refused_with)).await;
    backend
        .answer_conditions([
            json!({"ok":true,"satisfied":false,"issue":refused_with("ambiguous_target")["error"]}),
        ])
        .await;
    let mut spec = click_spec("not-yet");
    spec.steps[0].expect = saved();
    let report = fixture.run(spec, &backend).await;
    assert_eq!(report["status"], "completed");
    assert_eq!(backend.effects.load(Ordering::SeqCst), 1);
    assert_eq!(backend.execute_request_ids.lock().await.len(), 3);
    assert_eq!(backend.conditions.load(Ordering::SeqCst), 2);
    // The page may search for as long as the step has time.
    let requests = backend.requests.lock().await;
    for request in requests.iter().filter(|r| r["cmd"] != "cleanup") {
        let budget = request["timeoutMs"].as_u64().unwrap();
        assert!((1..=PLENTY).contains(&budget), "{request}");
    }
}

#[tokio::test]
async fn a_target_that_stays_ambiguous_is_the_reason_the_step_was_not_sent() {
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    backend
        .answer_execute(std::iter::repeat_with(|| refused_with("ambiguous_target")))
        .await;
    let mut spec = click_spec("ambiguous");
    spec.defaults.locator_timeout_ms = 50;
    let report = fixture.run(spec, &backend).await;
    assert_eq!(report["status"], "paused");
    assert_eq!(report["reason"], "ambiguous_target");
    assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
    assert_eq!(actions(&report), ["get", "continue", "cancel"]);
    assert_app_is_free(&fixture.manager(), "after-ambiguity").await;
}

#[tokio::test]
async fn a_condition_that_could_not_be_checked_says_why() {
    let not_yet = json!({"ok":true,"satisfied":false});
    let mut unclear = not_yet.clone();
    unclear["issue"] = refused_with("ambiguous_target")["error"].clone();
    let [unsent, ..] = no_time();
    // There is no time for a last check, or the page says the same until the end.
    let late = no_time().map(|then| (&unclear, then));
    for (answer, then) in late
        .into_iter()
        .chain([(&not_yet, unsent), (&unclear, unclear.clone())])
    {
        let fixture = Fixture::new();
        let backend = MockBackend::successful();
        let answers = std::iter::once(answer.clone()).chain(std::iter::repeat(then.clone()));
        backend.answer_conditions(answers).await;
        let report = fixture
            .run_out_of_time(&backend, |limit| {
                let mut spec = wait_spec("unchecked");
                spec.steps[0].timeout_ms = Some(limit);
                spec
            })
            .await;
        assert_eq!(report["reason"], "condition_timeout", "{then}");
        assert_eq!(report["blockedOutcome"]["execution"], "failed", "{then}");
        let error = &report["blockedOutcome"]["error"];
        assert_eq!(error["reason"], answer["issue"]["code"], "{then}");
        let message = error["message"].as_str().unwrap();
        let last_check = answer["issue"]["message"].as_str();
        let end = last_check.unwrap_or("within the remaining deadline");
        assert!(message.ends_with(end), "{message}");
    }
}

#[tokio::test]
async fn running_out_of_time_while_looking_for_the_target_sends_nothing() {
    let missing = refused_with("target_not_found");
    let mut click = click_spec("no-target");
    // The step is over before the time to look for its target is.
    click.defaults.locator_timeout_ms = PLENTY;
    let mut query = click.clone();
    let text = json!({"op":"query","target":{"by":"css","value":"button"},"query":{"kind":"text"}});
    query.steps[0].op = serde_json::from_value(text).unwrap();
    let [unsent, ..] = no_time();
    // There is no time for a last look, or the page says the same until the end.
    let late = no_time().map(|then| (&click, then));
    for (spec, then) in late
        .into_iter()
        .chain([(&query, unsent), (&click, missing.clone())])
    {
        let fixture = Fixture::new();
        let backend = MockBackend::successful();
        let answers = std::iter::once(missing.clone()).chain(std::iter::repeat(then.clone()));
        backend.answer_execute(answers).await;
        let report = fixture
            .run_out_of_time(&backend, |limit| {
                let mut spec = spec.clone();
                spec.steps[0].timeout_ms = Some(limit);
                spec
            })
            .await;
        assert_eq!(report["status"], "paused");
        assert_eq!(report["reason"], "target_not_found", "{then}");
        assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
        assert_eq!(report["blockedOutcome"]["effect"], "none");
        assert_eq!(report["mayHaveEffects"], false);
        assert_eq!(report["blockedStep"], "write");
        assert_eq!(actions(&report), ["get", "continue", "cancel"]);
        assert_eq!(fixture.manager().resources.quarantined(), 0);
        // Now it is there, and nothing has to run out of time any more.
        backend.answer_execute([]).await;
        let run = fixture.live(&report).await;
        run.lock().await.spec.as_mut().unwrap().steps[0].timeout_ms = None;
        let report = fixture.resume(&report, "continue", &backend).await;
        assert_eq!(report["status"], "completed");
        assert_eq!(backend.dispatches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn runs_that_overlap_take_turns() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let (first, second) = (held_backend(), MockBackend::successful());
    let one = manager
        .create(click_spec("one"), PRINCIPAL, first.clone())
        .await
        .unwrap();
    first.execute_started.notified().await;
    let two = manager
        .create(click_spec("two"), PRINCIPAL, second.clone())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let run_id = two.lock().await.report["runId"].clone();
    assert_eq!(fixture.get(&run_id).await["status"], "queued");
    assert_eq!(second.prepares.load(Ordering::SeqCst), 0);
    let_go(&first);
    assert_eq!(settled(&one).await["status"], "completed");
    assert_eq!(settled(&two).await["status"], "completed");
    assert_eq!(second.effects.load(Ordering::SeqCst), 1);
    let capabilities = fixture.call("workflow_capabilities", json!({})).await;
    let limits = &capabilities.unwrap()["limits"];
    assert_eq!(limits["activeRuns"], 1);
    assert_eq!(limits["queuedRuns"], MAX_LIVE_RUNS - 1);
}

/// One worker thread runs the task it woke last first, which let the next run
/// overtake every command that waited.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn runs_keep_their_order_and_commands_wait_for_one_run_at_most() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let backend = held_backend();
    let mut runs = Vec::new();
    for window in ["run 1", "run 2", "run 3", "run 4"] {
        let mut spec = click_spec(window);
        spec.window_id = window.into();
        let run = manager.create(spec, PRINCIPAL, backend.clone()).await;
        runs.push(run.unwrap());
        if runs.len() == 1 {
            backend.execute_started.notified().await;
        }
    }
    let mut commands = Vec::new();
    for (window, request) in [
        ("snapshot", LeaseRequest::shared(["ui/window/main"])),
        ("click", LeaseRequest::exclusive(["ui/window/main"])),
    ] {
        let (manager, backend) = (manager.clone(), backend.clone());
        let mut command = Box::pin(async move {
            let _lease = manager
                .resources
                .acquire_within(request, HANG)
                .await
                .unwrap();
            let done = json!({"cmd":"execute","context":{"windowId":window}});
            backend.requests.lock().await.push(done);
        });
        // Asked once, it is in line before the next one asks.
        tokio::select! {
            biased;
            () = &mut command => panic!("the first run has the app"),
            () = std::future::ready(()) => {}
        }
        commands.push(tokio::spawn(command));
    }
    let_go(&backend);
    for run in &runs {
        assert_eq!(settled(run).await["status"], "completed");
    }
    for command in commands {
        command.await.unwrap();
    }
    let requests = backend.requests.lock().await;
    let order: Vec<_> = requests
        .iter()
        .filter(|request| request["cmd"] == "execute")
        .map(|request| request["context"]["windowId"].as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        ["run 1", "snapshot", "click", "run 2", "run 3", "run 4"]
    );
}

#[tokio::test]
async fn a_run_whose_task_panics_ends_and_makes_room() {
    for (command, execution, actions_left) in [
        ("prepare", "not_dispatched", vec!["get"]),
        ("execute", "outcome_unknown", vec!["get", "reconcile"]),
    ] {
        let fixture = Fixture::new();
        let backend = MockBackend::successful();
        let mut spec = click_spec("resumed");
        spec.steps[0].expect = saved();
        backend.reject_prepare.store(true, Ordering::SeqCst);
        let paused = fixture.run(spec.clone(), &backend).await;
        *backend.panics_at.lock().await = Some(command);
        spec.run_key = "started".into();
        for report in [
            fixture.run(spec, &backend).await,
            fixture.resume(&paused, "continue", &backend).await,
        ] {
            assert_eq!(report["status"], "failed", "{command}");
            assert_eq!(report["reason"], "execution_failed");
            assert_eq!(report["blockedOutcome"]["execution"], execution);
            assert_eq!(report["mayHaveEffects"], execution == "outcome_unknown");
            assert_eq!(actions(&report), actions_left);
        }
        let manager = fixture.manager();
        assert_app_is_free(&manager, "next").await;
        let mut registry = manager.registry.lock().await;
        while registry.evict() {}
        assert!(registry.runs.is_empty());
    }
}

#[tokio::test]
async fn a_run_that_never_gets_its_turn_names_who_had_it() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let first = held_backend();
    let one = manager
        .create(click_spec("endless"), PRINCIPAL, first.clone())
        .await
        .unwrap();
    first.execute_started.notified().await;
    let mut line = Vec::new();
    for number in 0..5 {
        let spec = click_spec(&format!("in-line-{number}"));
        let backend = MockBackend::successful();
        line.push(manager.create(spec, PRINCIPAL, backend).await.unwrap());
    }
    let mut spec = click_spec("starved");
    spec.deadline_ms = 100;
    let report = fixture.run(spec, &MockBackend::successful()).await;
    assert_eq!(report["status"], "failed");
    assert_eq!(report["reason"], "resource_busy");
    assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
    let run_id = one.lock().await.report["runId"].clone();
    let holder = format!("workflow_run {}", run_id.as_str().unwrap());
    assert_eq!(
        report["blockedOutcome"]["data"]["holders"][0]["holder"],
        holder
    );
    let_go(&first);
    settled(&one).await;
    for run in &line {
        assert_eq!(settled(run).await["status"], "completed");
    }
}

#[tokio::test]
async fn a_report_keeps_nothing_of_the_states_before() {
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    backend.reject_prepare.store(true, Ordering::SeqCst);
    let paused = fixture.run(click_spec("paused-once"), &backend).await;
    assert_eq!(paused["reason"], "not_actionable");
    assert_eq!(paused["blockedStep"], "write");
    let completed = fixture.resume(&paused, "continue", &backend).await;
    assert_eq!(completed["status"], "completed");
    for field in ["reason", "blockedStep", "blockedOutcome"] {
        assert!(completed.get(field).is_none(), "{field}");
    }

    // A run that ended stays the way it ended.
    let mut spec = click_spec("starved");
    spec.deadline_ms = 1;
    let failed = fixture.run(spec, &backend).await;
    assert_eq!(failed["status"], "failed");
    let run = json!({"runId":failed["runId"]});
    let after = fixture.call("workflow_cancel", run).await.unwrap();
    for field in ["status", "reason", "revision", "allowedNextActions"] {
        assert_eq!(after[field], failed[field], "{field}");
    }
    assert!(after.get("cancellation").is_none());

    // Cancelled in the queue, a run never starts.
    let first = held_backend();
    let manager = fixture.manager();
    let one = manager
        .create(click_spec("first"), PRINCIPAL, first.clone())
        .await
        .unwrap();
    first.execute_started.notified().await;
    let queued = MockBackend::successful();
    let two = manager
        .create(click_spec("queued"), PRINCIPAL, queued.clone())
        .await
        .unwrap();
    let run = json!({"runId":two.lock().await.report["runId"]});
    fixture.call("workflow_cancel", run).await.unwrap();
    let cancelled = settled(&two).await;
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["reason"], "cancelled_before_dispatch");
    assert_eq!(cancelled["mayHaveEffects"], false);
    let_go(&first);
    assert_eq!(settled(&one).await["status"], "completed");
    assert_eq!(queued.prepares.load(Ordering::SeqCst), 0);
}

/// Asks for everything in a state, each time with a new run, and expects that
/// just what the state advertises is accepted.
async fn assert_actions(
    state: &str,
    expected: &[&str],
    prepare: impl AsyncFn(&mut Fixture) -> Value,
) {
    for action in ["continue", "reconcile", "cancel"] {
        let mut fixture = Fixture::new();
        let run_id = prepare(&mut fixture).await;
        let before = fixture.get(&run_id).await;
        assert_eq!(actions(&before)[0], "get", "{state}");
        assert_eq!(actions(&before)[1..], *expected, "{state}: {before}");
        let answer = if action == "cancel" {
            let run = json!({"runId":run_id});
            fixture.call("workflow_cancel", run).await
        } else {
            let mut args = continue_args(&before);
            args["runId"] = run_id;
            args["intent"] = json!(action);
            fixture.call("workflow_resume", args).await
        };
        let accepted = answer
            .as_ref()
            .is_ok_and(|after| after["revision"] != before["revision"]);
        assert_eq!(
            accepted,
            expected.contains(&action),
            "{state}, {action}: {answer:?}"
        );
    }
}

#[tokio::test]
async fn just_the_advertised_actions_are_accepted() {
    let successful = MockBackend::successful;
    assert_actions("not sent", &["continue", "cancel"], async |fixture| {
        let backend = successful();
        backend.reject_prepare.store(true, Ordering::SeqCst);
        fixture.run(click_spec("run"), &backend).await["runId"].clone()
    })
    .await;
    assert_actions("not sent in time", &["cancel"], async |fixture| {
        let backend = successful();
        backend.reject_prepare.store(true, Ordering::SeqCst);
        let run = fixture
            .manager()
            .create(click_spec("run"), PRINCIPAL, backend)
            .await
            .unwrap();
        let report = settled(&run).await;
        assert_eq!(report["status"], "paused");
        run.lock().await.started -= Duration::from_millis(PLENTY);
        report["runId"].clone()
    })
    .await;
    assert_actions("on a replaced page", &["cancel"], async |fixture| {
        let backend = successful();
        backend.reject_prepare_number.store(2, Ordering::SeqCst);
        *backend.prepare_refusal.lock().await = Some(refused_with("target_changed"));
        let report = fixture.run(two_step_spec("run"), &backend).await;
        assert_eq!(report["reason"], "target_changed");
        report["runId"].clone()
    })
    .await;
    assert_actions("not verified", &["reconcile", "cancel"], async |fixture| {
        let backend = successful();
        backend
            .answer_conditions([refused_with("semantic_version_changed")])
            .await;
        let mut spec = click_spec("run");
        spec.steps[0].expect = saved();
        fixture.run(spec, &backend).await["runId"].clone()
    })
    .await;
    assert_actions("unknown", &["cancel"], async |fixture| {
        let backend = successful();
        backend.lose_response.store(true, Ordering::SeqCst);
        fixture.run(click_spec("run"), &backend).await["runId"].clone()
    })
    .await;
    assert_actions("completed", &[], async |fixture| {
        fixture.run(click_spec("run"), &successful()).await["runId"].clone()
    })
    .await;
    assert_actions("failed", &[], async |fixture| {
        let mut spec = click_spec("run");
        spec.deadline_ms = 1;
        fixture.run(spec, &successful()).await["runId"].clone()
    })
    .await;
    assert_actions("cancelled", &[], async |fixture| {
        let backend = successful();
        backend.reject_prepare.store(true, Ordering::SeqCst);
        let report = fixture.run(click_spec("run"), &backend).await;
        let run = json!({"runId":report["runId"]});
        fixture.call("workflow_cancel", run).await.unwrap()["runId"].clone()
    })
    .await;
    // The clicks below never return, and end with the test.
    assert_actions("running", &["cancel"], async |fixture| {
        started(fixture, "run").await
    })
    .await;
    assert_actions("being cancelled", &[], async |fixture| {
        let run_id = started(fixture, "run").await;
        let run = json!({"runId":run_id});
        fixture.call("workflow_cancel", run).await.unwrap();
        run_id
    })
    .await;
    assert_actions("queued", &["cancel"], async |fixture| {
        started(fixture, "first").await;
        let run = fixture
            .manager()
            .create(click_spec("run"), PRINCIPAL, successful())
            .await
            .unwrap();
        run.lock().await.report["runId"].clone()
    })
    .await;
    assert_actions("interrupted", &[], async |fixture| {
        fixture.crash_while_writing("run").await
    })
    .await;
    assert_actions("read back from the journal", &[], async |fixture| {
        let backend = successful();
        backend.reject_prepare.store(true, Ordering::SeqCst);
        let run_id = fixture.run(click_spec("run"), &backend).await["runId"].clone();
        let mut registry = std::mem::take(&mut *fixture.manager().registry.lock().await);
        assert!(registry.runs.remove(run_id.as_str().unwrap()).is_some());
        run_id
    })
    .await;
}
/// A run whose click is with the page.
async fn started(fixture: &Fixture, key: &str) -> Value {
    let backend = held_backend();
    let run = fixture
        .manager()
        .create(click_spec(key), PRINCIPAL, backend.clone())
        .await
        .unwrap();
    backend.execute_started.notified().await;
    run.lock().await.report["runId"].clone()
}

#[tokio::test]
async fn the_oldest_finished_run_makes_room_and_stays_readable() {
    let fixture = Fixture::new();
    let manager = fixture.manager();
    let backend = MockBackend::successful();
    let oldest = fixture.run(click_spec("oldest"), &backend).await;
    let mut registry = manager.registry.lock().await;
    while registry.runs.len() < MAX_RUNS {
        let run_id = uuid::Uuid::new_v4().to_string();
        let run = manager.recovered(JournalRecord {
            run_id: run_id.clone(),
            revision: 1,
            event_seq: 1,
            event: "run_completed".into(),
            app_instance_id: manager.app_instance_id.clone(),
            spec_hash: String::new(),
            run_key_hash: run_id.clone(),
            principal_hash: String::new(),
            report: json!({"runId":run_id,"status":"completed"}),
        });
        registry.by_key.insert(run_id.clone(), run_id.clone());
        registry.runs.insert(run_id, Arc::new(Mutex::new(run)));
    }
    drop(registry);
    let newest = fixture.run(click_spec("newest"), &backend).await;
    assert_eq!(newest["status"], "completed");
    let registry = manager.registry.lock().await;
    assert_eq!(registry.runs.len(), MAX_RUNS);
    assert_eq!(registry.by_key.len(), MAX_RUNS);
    assert!(
        !registry
            .runs
            .contains_key(oldest["runId"].as_str().unwrap())
    );
    drop(registry);
    let report = fixture.get(&oldest["runId"]).await;
    assert_eq!(report["status"], "completed");
    assert_eq!(report["recoveredFromJournal"], true);
    // Its key still stands for it, so the click is not repeated.
    let again = fixture.run(click_spec("oldest"), &backend).await;
    assert_eq!(again["runId"], oldest["runId"]);
    assert_eq!(backend.effects.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn finished_runs_give_their_memory_to_new_runs_and_inspections() {
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    fixture.run(click_spec("measure"), &backend).await;
    let one = fixture.manager().memory.used_bytes();
    assert!(one < 32 * 1024, "a small run is charged {one} bytes");

    let mut service = WorkflowService::new(fixture.directory.join("small"));
    service.memory = super::super::budget::MemoryBudget::new(one * 4);
    let manager = Arc::new(service);
    let start = async |key: String, backend: &Arc<MockBackend>| {
        let created = manager
            .create(click_spec(&key), PRINCIPAL, backend.clone())
            .await;
        Ok::<_, Value>(settled(&created?).await)
    };
    for n in 0..12 {
        let report = start(format!("run-{n}"), &backend).await.unwrap();
        assert_eq!(report["status"], "completed");
    }
    assert!((2..=4).contains(&manager.registry.lock().await.runs.len()));
    drop(manager.reserve_inspection_memory(one * 4).unwrap());
    assert!(manager.registry.lock().await.runs.is_empty());

    // A run that can still go on keeps its memory.
    let mut paused = 0;
    let refused = loop {
        backend.reject_prepare.store(true, Ordering::SeqCst);
        match start(format!("paused-{paused}"), &backend).await {
            Ok(report) => assert_eq!(report["status"], "paused"),
            Err(refused) => break refused,
        }
        paused += 1;
    };
    assert_eq!(refused["code"], "resource_busy");
    assert_eq!(manager.registry.lock().await.runs.len(), paused);
    let refused = manager.reserve_inspection_memory(one * 4).unwrap_err();
    assert_eq!(refused["code"], "resource_busy");
    assert_eq!(manager.registry.lock().await.runs.len(), paused);
}

#[tokio::test]
async fn a_refusal_of_the_bridge_keeps_its_own_code() {
    let (bridge, _page) = crate::bridge::test_queued_bridge().await;
    let fixture = Fixture::new();
    let backend = MockBackend::successful();
    *backend.bridge_refusal.lock().await = Some("window_not_visible: window 'main' is hidden");
    let report = fixture.run(click_spec("hidden"), &backend).await;
    assert_eq!(report["status"], "paused");
    assert_eq!(report["reason"], "window_not_visible");
    assert_eq!(report["blockedOutcome"]["execution"], "not_dispatched");
    assert_eq!(actions(&report), ["get", "continue", "cancel"]);
    *backend.bridge_refusal.lock().await = None;
    let report = fixture.resume(&report, "continue", &backend).await;
    assert_eq!(report["status"], "completed");

    // The same through the real bridge, here of an app without a window.
    let app = AppBackend {
        bridge,
        app: None,
        state: fixture.state.clone(),
        principal: PRINCIPAL.into(),
    };
    let ask = || app.call("main", json!({"cmd":"condition"}), 1000, "request".into());
    let outcome = ask().await.unwrap_err();
    assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
    assert_eq!(outcome.error.unwrap().code, "window_not_ready");
    fixture.state.workflow.set_token(None);
    assert_eq!(cause(ask().await.unwrap_err()).code, "unauthorized");
}
