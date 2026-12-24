use super::*;
use crate::bridge::{run_native_harness, test_page_message, test_queued_bridge};
use crate::handlers::{debug_mark, ipc_get_captured, ipc_monitor};
use crate::protocol::{Response, ResponsePayload};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn test_state() -> (PluginState, PathBuf) {
    let dir = std::env::temp_dir().join(format!("connector-monitor-{}", uuid::Uuid::new_v4()));
    (PluginState::new(dir.clone()).unwrap(), dir)
}

type Answer = Box<dyn FnMut(&str) -> Value + Send>;

/// The window `main`. Its page answers each start and stop with what it was
/// opened with, and each check with `check`.
struct Page {
    bridge: Bridge,
    scripts: Arc<Mutex<Vec<String>>>,
    check: Arc<Mutex<Answer>>,
    task: tokio::task::JoinHandle<()>,
}

/// Whether the page is only asked if its calls still reach the log. A start
/// and a stop bring the code that observes them.
fn is_check(script: &str) -> bool {
    !script.contains("capture_self_test")
}

impl Drop for Page {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Page {
    async fn open(mut answer: impl FnMut(&str) -> Value + Send + 'static) -> Self {
        let (bridge, mut rx) = test_queued_bridge().await;
        let scripts = Arc::new(Mutex::new(Vec::new()));
        let recording: Answer = Box::new(|_| page_says(json!({"applied": true})));
        let check = Arc::new(Mutex::new(recording));
        let task = {
            let (bridge, scripts, check) = (bridge.clone(), scripts.clone(), check.clone());
            tokio::spawn(async move {
                while let Some(command) = rx.recv().await {
                    let command: Value = serde_json::from_str(&command).unwrap();
                    let script = command["script"].as_str().unwrap();
                    let mut reply = json!({"result": 1});
                    if script.contains("connectorIpcMonitor") {
                        scripts.lock().unwrap().push(script.to_owned());
                        reply = if is_check(script) {
                            (check.lock().unwrap())(script)
                        } else {
                            answer(script)
                        };
                    }
                    reply["id"] = command["id"].clone();
                    test_page_message(&bridge, reply).await;
                }
            })
        };
        Self {
            bridge,
            scripts,
            check,
            task,
        }
    }

    /// A page that does what it is told.
    async fn working() -> Self {
        Self::open(|script| {
            let on = !script.contains(r#"("main", null, "#);
            page_says(json!({"applied": on, "transport": "custom_protocol"}))
        })
        .await
    }

    async fn monitor(&self, action: &str, state: &PluginState) -> Response {
        ipc_monitor("m", action, "main", state, &self.bridge).await
    }

    fn on_check(&self, answer: impl FnMut(&str) -> Value + Send + 'static) {
        *self.check.lock().unwrap() = Box::new(answer);
    }

    /// How often it was told to start or to stop.
    fn asked(&self) -> usize {
        self.count(false)
    }

    fn checked(&self) -> usize {
        self.count(true)
    }

    fn count(&self, checks: bool) -> usize {
        let scripts = self.scripts.lock().unwrap();
        let counted = scripts.iter().filter(|script| is_check(script) == checks);
        counted.count()
    }
}

fn page_says(mut reply: Value) -> Value {
    reply["windowId"] = "main".into();
    reply["pageEpoch"] = "page".into();
    json!({ "result": reply })
}

fn ok(response: Response) -> Value {
    match response.payload {
        ResponsePayload::Success { result } => result,
        ResponsePayload::Error { error } => panic!("{error}"),
    }
}

fn token(state: &PluginState) -> Option<String> {
    state.capture.monitors()["main"].token.clone()
}

/// A message of the page that holds `token`, and the host's answer to it.
fn push(state: &PluginState, token: &Option<String>, calls: Value) -> Value {
    let batch = json!({"monitor": {"token": token, "calls": calls, "dropped": 0}});
    state.capture.ingest("main", batch, &state.workflow)
}

fn call(id: &str, status: &str, more: Value) -> Value {
    let mut call =
        json!({"id": id, "command": format!("cmd_{id}"), "timestamp": 1000, "status": status});
    for (key, value) in more.as_object().unwrap() {
        call[key] = value.clone();
    }
    call
}

async fn captured(state: &PluginState) -> Value {
    ok(ipc_get_captured("c", None, None, 100, None, None, state).await)
}

fn lines(dir: &std::path::Path) -> Vec<Value> {
    let log = std::fs::read_to_string(dir.join("ipc.log")).unwrap();
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The script as it is sent, in a page with a Tauri `invoke`, and what that
/// page reports read back from the log.
#[tokio::test]
async fn the_real_page_script_fills_the_log() {
    let (state, dir) = test_state();
    let ran = Arc::new(Mutex::new(Value::Null));
    let page = Page::open({
        let ran = ran.clone();
        move |script| {
            let program = r#"__CONNECTOR_RUN__("page", async function () {
                const sent = [];
                window.TextEncoder = class { encode(text) { return { length: unescape(encodeURIComponent(text)).length }; } };
                window.__TAURI_INTERNALS__ = { metadata: { currentWindow: { label: "main" } }, async invoke(command, args) {
                    if (command === "plugin:connector|push_capture_events") { sent.push(args.payload); return { continueMonitor: true }; }
                    if (command === "read_file") throw { code: "ENOENT" };
                    return command === "stuck" ? new Promise(() => {}) : { saved: true };
                } };
                const reply = await SCRIPT;
                const { invoke } = window.__TAURI_INTERNALS__;
                await invoke("save", { theme: "dark" });
                await invoke("read_file", { path: "/tmp/a" }).catch(() => {});
                await invoke("import", { text: "x".repeat(5000) });
                invoke("stuck", { id: 1 });
                await new Promise((resolve) => setTimeout(resolve, 200));
                return { reply, sent };
            });"#;
            let case = json!([{"id": "page", "strings": true, "scripts": [program.replace("SCRIPT", script)]}]);
            let Some(out) = run_native_harness(&case) else {
                return page_says(json!({"applied": true}));
            };
            let result = out["page"]["result"].clone();
            let reply = json!({"result": result["reply"]});
            *ran.lock().unwrap() = result;
            reply
        }
    })
    .await;
    let started = ok(page.monitor("start", &state).await);
    let ran = ran.lock().unwrap().take();
    if ran.is_null() {
        eprintln!("node unavailable; skipping");
        return;
    }
    assert_eq!(started["monitoring"], true, "{started}");
    assert_eq!(started["applied"], true);
    for batch in ran["sent"].as_array().unwrap() {
        let answer = state.capture.ingest("main", batch.clone(), &state.workflow);
        assert_eq!(answer["continueMonitor"], true, "{batch}");
    }

    let result = captured(&state).await;
    let events = result["events"].as_array().unwrap();
    let shown: Vec<Value> = events
        .iter()
        .map(|e| json!([e["command"], e["status"], e["error"], e["window_id"]]))
        .collect();
    let expected = json!([
        ["save", "succeeded", null, "main"],
        ["read_file", "failed", "{\"code\":\"ENOENT\"}", "main"],
        ["import", "succeeded", null, "main"],
        ["stuck", "started", null, "main"]
    ]);
    assert_eq!(json!(shown), expected);
    assert_eq!(events[0]["args"], json!({"theme": "dark"}));
    assert!(events[0]["duration_ms"].is_u64() && events[0]["timestamp"].is_u64());
    assert_eq!(events[2]["args"].as_str().unwrap().len(), 4096);
    assert_eq!(events[2]["args_truncated"], true);
    assert_eq!(events[2]["args_length"], 5011);
    assert_eq!(events[3]["duration_ms"], Value::Null);
    assert_eq!(result["monitors"][0]["applied"], true);

    // The read has asked the page. This is what it sent.
    let script = page.scripts.lock().unwrap().pop().unwrap();
    assert!(is_check(&script));
    let program = r#"__CONNECTOR_RUN__("page", async function () {
        window.__TAURI_INTERNALS__ = { metadata: { currentWindow: { label: "main" } } };
        window.__CONNECTOR_CAPTURE__ = { checkLog: async (token) => ({ applied: true, token }) };
        return SCRIPT;
    });"#;
    let case =
        json!([{"id": "page", "strings": true, "scripts": [program.replace("SCRIPT", &script)]}]);
    let reply = run_native_harness(&case).unwrap()["page"]["result"].take();
    assert!(answered("main", &reply), "{reply}");
    assert_eq!(reply["token"], json!(token(&state)));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn reading_the_log_finds_out_that_the_page_no_longer_fills_it() {
    let (state, dir) = test_state();
    let page = Page::working().await;
    ok(page.monitor("start", &state).await);
    let monitor = async || captured(&state).await["monitors"][0].clone();
    assert_eq!(monitor().await["applied"], true);

    page.on_check(|_| page_says(json!({"applied": null, "reason": "self_test_timeout"})));
    let unknown = monitor().await;
    assert_eq!(unknown["applied"], Value::Null, "the page is busy");
    assert_eq!(unknown["reason"], "self_test_timeout");

    page.on_check(|_| page_says(json!({"applied": false, "reason": "hook_bypassed"})));
    for _ in 0..2 {
        let missed = monitor().await;
        assert_eq!(missed["applied"], false);
        assert_eq!(missed["reason"], "hook_bypassed");
        assert!(missed["message"].as_str().unwrap().contains("window.fetch"));
    }
    assert_eq!(page.checked(), 3, "the log has a gap until the next start");
    assert_eq!(page.asked(), 1, "a check starts nothing");

    page.on_check(|_| page_says(json!({"applied": true})));
    ok(page.monitor("start", &state).await);
    let again = monitor().await;
    assert_eq!(again["applied"], true);
    assert!(again.get("reason").is_none(), "{again}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn an_answer_does_not_count_for_the_page_that_comes_next() {
    let (state, dir) = test_state();
    let reload = {
        let capture = state.capture.clone();
        move || capture.window_closed("main")
    };
    let page = Page::open({
        let (reload, mut starts) = (reload.clone(), 0);
        move |_| {
            starts += 1;
            if starts == 1 {
                reload();
            }
            page_says(json!({"applied": true}))
        }
    })
    .await;
    let applied = async || captured(&state).await["monitors"][0]["applied"].clone();
    let outcome = page.monitor("start", &state).await.outcome.unwrap();
    assert_eq!(outcome.error.unwrap().code, "target_changed");
    assert_eq!(
        applied().await,
        Value::Null,
        "the new page was not told yet"
    );
    let ready = async || {
        let capture = &state.capture;
        capture.page_changed("main", &state, &page.bridge).await
    };
    ready().await;
    assert_eq!(page.asked(), 2);
    assert_eq!(applied().await, true);

    page.on_check(move |_| {
        reload();
        page_says(json!({"applied": true}))
    });
    assert_eq!(applied().await, Value::Null);
    ready().await;
    assert_eq!(page.asked(), 3);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn calls_that_did_not_make_it_into_the_log_are_counted_once() {
    let (state, dir) = test_state();
    let page = Page::open(|script| {
        let stopped = json!({"applied": false, "drainConfirmed": false, "dropped": 66, "reason": "hook_bypassed"});
        let started = json!({"applied": true, "startupCalls": 200, "dropped": 60});
        let stop = script.contains(r#"("main", null, "#);
        page_says(if stop { stopped } else { started })
    })
    .await;
    let started = ok(page.monitor("start", &state).await);
    assert_eq!(started["startupCalls"], 200);
    assert_eq!(started["droppedCalls"], 60);
    for dropped in [60, 63] {
        let batch = json!({"token": token(&state), "calls": [], "dropped": dropped});
        let batch = json!({ "monitor": batch });
        state.capture.ingest("main", batch, &state.workflow);
        let monitor = captured(&state).await["monitors"][0].clone();
        assert_eq!(monitor["droppedCalls"], dropped);
    }
    // Another report failed while the page was asked.
    for (applied, dropped) in [(json!(true), 64), (Value::Null, 65)] {
        page.on_check(move |_| page_says(json!({"applied": applied, "dropped": dropped})));
        let monitor = captured(&state).await["monitors"][0].clone();
        assert_eq!(monitor["droppedCalls"], dropped);
    }
    let stopped = ok(page.monitor("stop", &state).await);
    assert_eq!(stopped["droppedCalls"], 66);
    assert_eq!(stopped["drainConfirmed"], false);
    assert_eq!(stopped["reason"], "hook_bypassed", "calls may be missing");
    assert!(stopped["message"].is_string());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_call_has_one_entry_and_stopping_closes_the_open_ones() {
    let (state, dir) = test_state();
    let page = Page::working().await;
    ok(page.monitor("start", &state).await);
    let token = token(&state);
    let args = json!({"args": "{\"id\":7}"});
    push(&state, &token, json!([call("a", "started", args.clone())]));
    push(&state, &token, json!([call("b", "started", args)]));
    let events = captured(&state).await["events"].clone();
    assert_eq!(events.as_array().unwrap().len(), 2, "both are still open");
    assert_eq!(events[0]["status"], "started");
    let end = json!({"durationMs": 12.6, "error": "disk full", "errorLength": 5000});
    push(&state, &token, json!([call("a", "failed", end)]));

    let stopped = ok(page.monitor("stop", &state).await);
    assert_eq!(stopped["applied"], false);
    assert_eq!(stopped["monitoring"], false);
    let result = captured(&state).await;
    let events = result["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "one entry for each call: {events:?}");
    assert_eq!(events[0]["status"], "failed");
    assert_eq!(events[0]["args"], json!({"id": 7}));
    assert_eq!(events[0]["duration_ms"], 13);
    assert_eq!(events[0]["error"], "disk full");
    assert_eq!(events[0]["error_truncated"], true);
    assert_eq!(events[0]["error_length"], 5000);
    assert_eq!(events[1]["status"], "observation_interrupted");
    assert_eq!(events[1]["args"], json!({"id": 7}));
    assert_eq!(result["monitors"], json!([]));
    assert_eq!(
        lines(&dir).len(),
        4,
        "the file keeps the start of each call"
    );
    let late = push(&state, &token, json!([call("c", "started", json!({}))]));
    assert_eq!(late["continueMonitor"], false);
    assert_eq!(lines(&dir).len(), 4);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_reload_interrupts_open_calls_and_the_new_page_is_logged_again() {
    let (state, dir) = test_state();
    let page = Page::working().await;
    state
        .capture
        .page_changed("main", &state, &page.bridge)
        .await;
    assert_eq!(page.asked(), 0, "nobody asked for a log");
    ok(page.monitor("start", &state).await);
    let old = token(&state);
    push(&state, &old, json!([call("a", "started", json!({}))]));

    // What the plugin does when a page starts to load, and when it is ready.
    state.capture.window_closed("main");
    let result = captured(&state).await;
    assert_eq!(result["events"][0]["status"], "observation_interrupted");
    assert_eq!(result["monitors"][0]["desired"], true);
    assert_eq!(result["monitors"][0]["applied"], Value::Null);
    let late = push(&state, &old, json!([call("a", "succeeded", json!({}))]));
    assert_eq!(late["continueMonitor"], false, "that page is gone");
    state
        .capture
        .page_changed("main", &state, &page.bridge)
        .await;
    assert_eq!(page.asked(), 2);
    let new = token(&state);
    assert_ne!(old, new);
    let start = json!({"startup": true, "args": "{}", "durationMs": 1});
    push(&state, &new, json!([call("b", "succeeded", start)]));
    let result = captured(&state).await;
    assert_eq!(result["events"][1]["command"], "cmd_b");
    assert_eq!(result["events"][1]["startup"], true);
    assert_eq!(result["monitors"][0]["applied"], true);

    state
        .capture
        .page_changed("main", &state, &page.bridge)
        .await;
    assert_eq!(page.asked(), 2, "this page has its log already");
    ok(page.monitor("stop", &state).await);
    state.capture.window_closed("main");
    state
        .capture
        .page_changed("main", &state, &page.bridge)
        .await;
    assert_eq!(page.asked(), 3, "a stopped log stays off");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn each_page_that_goes_away_leaves_a_gap_in_the_log() {
    let (state, dir) = test_state();
    let page = Page::working().await;
    let gaps = |report: &Value| report.get("pageGaps").cloned();
    assert_eq!(gaps(&ok(page.monitor("start", &state).await)), None);
    for n in 1..=2 {
        // The second time there is no page that could have made calls: the
        // window was closed, or its next page was not told yet.
        for _ in 0..2 {
            state.capture.window_closed("main");
            let monitor = captured(&state).await["monitors"][0].clone();
            assert_eq!(gaps(&monitor), Some(json!(n)));
        }
        state
            .capture
            .page_changed("main", &state, &page.bridge)
            .await;
    }
    for _ in 0..2 {
        let stopped = ok(page.monitor("stop", &state).await);
        assert_eq!(gaps(&stopped), Some(json!(2)), "stopping leaves no gap");
        state.capture.window_closed("main");
    }
    assert_eq!(gaps(&ok(page.monitor("start", &state).await)), None);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_page_that_could_not_be_told_is_said_to_miss_calls() {
    let (state, dir) = test_state();
    let busy = WorkflowError::new("resource_busy", "acquiring", "The window is in use");
    let report = async || {
        state.capture.monitor_problem("main", &busy);
        captured(&state).await["monitors"][0].clone()
    };
    let page = Page::working().await;
    ok(page.monitor("start", &state).await);
    state.capture.window_closed("main");
    let missed = report().await;
    assert_eq!(missed["applied"], false);
    assert_eq!(missed["reason"], "resource_busy");
    assert_eq!(missed["message"], "The window is in use");
    // The next page has better luck.
    state.capture.window_closed("main");
    assert_eq!(
        captured(&state).await["monitors"][0]["applied"],
        Value::Null
    );
    state
        .capture
        .page_changed("main", &state, &page.bridge)
        .await;
    assert_eq!(captured(&state).await["monitors"][0]["applied"], true);

    // One that was told may do it, although its answer got lost.
    let lost = WorkflowError::new("outcome_unknown", "dispatching", "No answer in time");
    let lost = Err(Box::new(ExecutionOutcome::unknown(lost)));
    state
        .capture
        .monitors()
        .get_mut("main")
        .unwrap()
        .note("main", &lost);
    state.capture.monitor_problem("main", &busy);
    let unknown = state.capture.monitor_reports()[0].clone();
    assert_eq!(unknown["applied"], Value::Null);
    assert_eq!(unknown["reason"], "resource_busy");
    assert_eq!(captured(&state).await["monitors"][0]["applied"], true);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_page_that_is_still_starting_is_asked_again() {
    let (state, dir) = test_state();
    let mut answers = vec![
        page_says(json!({"applied": true})),
        page_says(json!({"applied": false, "reason": "self_test_timeout"})),
        page_says(json!({"applied": true})),
    ];
    let page = Page::open(move |_| answers.pop().unwrap()).await;
    ok(page.monitor("start", &state).await);
    state.capture.window_closed("main");
    let request = crate::workflow::resources::LeaseRequest::exclusive(["ui/window/main"]);
    let busy = state.workflow.resources.try_acquire(request).unwrap();
    let release = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(page.asked(), 1, "a command is using the window");
        drop(busy);
    };
    let ready = state.capture.page_changed("main", &state, &page.bridge);
    tokio::join!(ready, release);
    assert_eq!(page.asked(), 3);
    assert_eq!(captured(&state).await["monitors"][0]["applied"], true);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn calls_that_cannot_be_observed_are_said_to_be() {
    let (state, dir) = test_state();
    let unobservable =
        json!({"applied": false, "transport": "post_message", "reason": "post_message"});
    let page = Page::open(move |_| page_says(unobservable.clone())).await;
    let outcome = page.monitor("start", &state).await.outcome.unwrap();
    assert_eq!(outcome.execution, ExecutionStatus::Failed);
    assert_eq!(outcome.effect, EffectStatus::None);
    let error = outcome.error.unwrap();
    assert_eq!(error.code, "observation_failed");
    assert!(error.message.contains("Content Security Policy"));
    assert_eq!(outcome.data["applied"], false);
    assert_eq!(outcome.data["monitoring"], false);
    assert_eq!(outcome.data["reason"], "post_message");
    assert_eq!(outcome.data["transport"], "post_message");
    let monitor = captured(&state).await["monitors"][0].clone();
    assert_eq!(monitor["applied"], false, "an empty log is explained");
    assert_eq!(monitor["reason"], "post_message");
    // The next page may be better, but this one is not asked over and over.
    state.capture.window_closed("main");
    state
        .capture
        .page_changed("main", &state, &page.bridge)
        .await;
    assert_eq!(page.asked(), 2);

    // The same, noticed by the page while it was logging.
    let page = Page::working().await;
    ok(page.monitor("start", &state).await);
    let batch = json!({"monitor": {"token": token(&state), "calls": [], "dropped": 3, "lost": "post_message"}});
    state.capture.ingest("main", batch, &state.workflow);
    let monitor = captured(&state).await["monitors"][0].clone();
    assert_eq!(monitor["applied"], false);
    assert_eq!(monitor["reason"], "post_message");
    assert_eq!(monitor["droppedCalls"], 3);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_toggle_without_an_answer_is_harmless_and_calls_prove_that_it_worked() {
    let (state, dir) = test_state();
    let page = Page::open(|_| json!({"error": "Error: no answer", "effect": "possible"})).await;
    let response = page.monitor("start", &state).await;
    assert_eq!(response.outcome.unwrap().effect, EffectStatus::None);
    let applied = || state.capture.monitor_reports()[0]["applied"].clone();
    assert_eq!(applied(), Value::Null, "nobody knows");
    push(&state, &token(&state), json!([]));
    assert_eq!(applied(), Value::Null, "a check reports no calls either");
    push(
        &state,
        &token(&state),
        json!([call("a", "started", json!({}))]),
    );
    assert_eq!(applied(), true);
    assert!(state.capture.monitor_reports()[0].get("reason").is_none());

    let (bridge, state) = (&page.bridge, &state);
    let missing = ipc_monitor("m", "start", "no-such-window", state, bridge).await;
    let outcome = missing.outcome.unwrap();
    assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
    assert_eq!(outcome.data["desired"], false, "nothing was done");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn filters_use_the_call_itself_and_wrong_ones_are_refused() {
    let (state, dir) = test_state();
    let page = Page::working().await;
    ok(page.monitor("start", &state).await);
    let mark = ok(debug_mark("d", None, &state).await);
    let at = mark["timestampMs"].as_u64().unwrap();
    let mark = mark["markId"].as_str().unwrap();
    // Keys are sorted in a line, so these arguments come before its timestamp.
    let old = json!({"timestamp": at - 1, "args": format!("{{\"timestamp\":{}}}", at + 9)});
    let new = json!({"timestamp": at, "args": "{\"timestamp\":1,\"path\":\"/A.txt\"}"});
    let token = token(&state);
    push(
        &state,
        &token,
        json!([call("old", "started", old), call("new", "started", new)]),
    );
    push(&state, &token, json!([call("new", "succeeded", json!({}))]));
    let commands = async |filter, pattern, since, mark| {
        let result = ipc_get_captured("c", filter, pattern, 100, since, mark, &state).await;
        let events = ok(result)["events"].as_array().unwrap().clone();
        let command = |event: &Value| event["command"].as_str().unwrap().to_owned();
        events.iter().map(command).collect::<Vec<_>>()
    };
    assert_eq!(commands(None, None, Some(at), None).await, ["cmd_new"]);
    assert_eq!(commands(None, None, None, Some(mark)).await, ["cmd_new"]);
    assert_eq!(
        commands(None, None, Some(at + 1), Some(mark)).await,
        [""; 0]
    );
    assert_eq!(
        commands(Some("/a.TXT"), None, None, None).await,
        ["cmd_new"]
    );
    assert_eq!(
        commands(None, Some(r#""status":"started""#), None, None).await,
        ["cmd_old"],
        "the other call has ended"
    );
    for (pattern, mark, says) in [
        (Some("("), None, "Invalid regex"),
        (None, Some("mark_0_x"), "Unknown mark"),
    ] {
        let refused = ipc_get_captured("c", None, pattern, 100, None, mark, &state).await;
        let outcome = refused.outcome.unwrap();
        assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
        let error = outcome.error.unwrap();
        assert_eq!(error.code, "invalid_arguments");
        assert!(error.message.contains(says), "{}", error.message);
    }
    let bogus = page.monitor("bogus", &state).await.outcome.unwrap();
    assert_eq!(bogus.error.unwrap().code, "invalid_arguments");
    assert_eq!(page.asked(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_page_must_confirm_window_state_and_epoch() {
    let reply = json!({"windowId":"main","applied":true,"pageEpoch":"a"});
    assert!(answered("main", &reply));
    for (key, value) in [
        ("windowId", json!("other")),
        ("applied", Value::Null),
        ("pageEpoch", json!("")),
    ] {
        let mut wrong = reply.clone();
        wrong[key] = value;
        assert!(!answered("main", &wrong), "{key}");
    }
    assert!(!answered("main", &json!(true)));
}

/// Each report is a command of its own, so one can overtake another. Tauri also
/// sends one again if it takes the first try for failed.
#[test]
fn a_finished_call_reads_the_same_in_whatever_order_its_reports_arrive() {
    let start = json!({"args": "{\"text\":\"xx", "argsLength": 9000, "startup": true});
    for (status, more) in [
        ("succeeded", json!({"durationMs": 3})),
        (
            "failed",
            json!({"durationMs": 3, "error": "disk", "errorLength": 5000}),
        ),
    ] {
        let mut end = start.clone();
        for (key, value) in more.as_object().unwrap() {
            end[key] = value.clone();
        }
        let (start, end) = (
            call("a", "started", start.clone()),
            call("a", status, end.clone()),
        );
        let mut seen = Vec::new();
        for order in [
            vec![&start, &end],
            vec![&end, &start],
            vec![&start, &end, &start, &end],
            vec![&end, &end, &start, &start],
        ] {
            let mut monitor = Monitor::default();
            let mut lines = Vec::new();
            for call in &order {
                lines.extend(monitor.record("main", &json!({ "calls": [call] })));
            }
            assert!(monitor.detach().is_empty(), "nothing was interrupted");
            seen.push(lines.pop().unwrap());
        }
        assert_eq!(seen[0]["status"], status);
        assert_eq!(seen[0]["args_length"], 9000);
        assert_eq!(seen[0]["error"], more["error"]);
        assert!(seen.iter().all(|line| *line == seen[0]), "{seen:?}");
    }
}

#[tokio::test]
async fn a_late_start_does_not_bring_back_a_call_that_was_cleared() {
    let (state, dir) = test_state();
    let page = Page::working().await;
    ok(page.monitor("start", &state).await);
    let token = token(&state);
    push(&state, &token, json!([call("a", "succeeded", json!({}))]));
    assert_eq!(captured(&state).await["events"][0]["status"], "succeeded");
    ok(crate::handlers::clear_logs("c", "ipc", &page.bridge, &state).await);
    push(&state, &token, json!([call("a", "started", json!({}))]));
    push(&state, &token, json!([call("b", "started", json!({}))]));
    let events = captured(&state).await["events"].clone();
    assert_eq!(events.as_array().unwrap().len(), 1, "{events}");
    assert_eq!(events[0]["id"], "b");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn open_calls_are_bounded_and_senseless_ones_ignored() {
    let mut monitor = Monitor::default();
    let batch = |calls: Value| json!({ "calls": calls });
    for i in 0..OPEN_CALLS {
        let started = call(&i.to_string(), "started", json!({}));
        assert_eq!(monitor.record("main", &batch(json!([started]))).len(), 1);
    }
    let one_more = json!([call("last", "started", json!({}))]);
    let lines = monitor.record("main", &batch(one_more));
    assert_eq!(lines[0]["command"], "cmd_0");
    assert_eq!(lines[0]["status"], INTERRUPTED);
    assert_eq!(lines[1]["command"], "cmd_last");
    assert_eq!(monitor.open.len(), OPEN_CALLS);
    let senseless = json!([
        {"id": "x"}, 7, call(&"y".repeat(200), "started", json!({})),
        call("1", "committed", json!({}))
    ]);
    assert!(monitor.record("main", &batch(senseless)).is_empty());
    assert_eq!(monitor.open.len(), OPEN_CALLS);

    // One that was given up for the limit still gets its end.
    for i in 0..=OPEN_CALLS {
        let ended = call(&i.to_string(), "succeeded", json!({}));
        assert_eq!(monitor.record("main", &batch(json!([ended]))).len(), 1);
    }
    assert_eq!(monitor.ended.len(), OPEN_CALLS);
    assert_eq!(monitor.ended[0], "1", "the oldest is forgotten first");
    assert_eq!(monitor.detach().len(), 1, "cmd_last is still open");
    assert!(monitor.ended.is_empty(), "the next page has other calls");
}
