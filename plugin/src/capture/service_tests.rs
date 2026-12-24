use super::*;
use std::cell::RefCell;

type Answer = Box<dyn FnMut(&Value) -> Value>;
thread_local! {
    /// What the page answers to its capture script's commands. Without one the
    /// bridge has no window to ask.
    static PAGE: RefCell<Option<Answer>> = const { RefCell::new(None) };
}

/// The page is there until this is dropped.
struct Page;
impl Page {
    fn open(answer: impl FnMut(&Value) -> Value + 'static) -> Self {
        PAGE.set(Some(Box::new(answer)));
        Self
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        PAGE.set(None);
    }
}
pub(super) fn page_reply(args: &Value) -> Option<Value> {
    PAGE.with_borrow_mut(|page| page.as_mut().map(|answer| answer(args)))
}

#[tokio::test]
async fn capture_anonymous_rejected_before_dispatch_and_legacy_clear_isolated() {
    let path =
        std::env::temp_dir().join(format!("connector-capture-test-{}", uuid::Uuid::new_v4()));
    let state = PluginState::new(path.clone()).unwrap();
    state.workflow.set_token(Some("x".repeat(32)));
    let bridge = Bridge::start().unwrap();
    let denied = handle("ipc_capture", &json!({"action":"start"}), &state, &bridge)
        .await
        .unwrap_err();
    assert_eq!(denied["code"], "unauthorized");
    assert_eq!(bridge.status().await["pending"], 0);
    let domain = state
        .workflow
        .inspection_authorize(&json!({"authToken":"x".repeat(32)}))
        .unwrap();
    let (id, source) = {
        let mut s = state.capture.store.lock().unwrap();
        let source = s.source("main", json!({"windowId":"main","pageEpoch":"p"}));
        let id = s
            .start(domain, "main", CaptureOptions::default(), &source)
            .unwrap();
        (id, source)
    };
    state.capture.ingest("main",json!({"sourceId":source,"events":[{"sourceSequence":1,"invocationId":"private-invocation","command":"private-business","wallTimeMs":1,"phase":"started"}]}),&state.workflow);
    assert!(
        std::fs::read_to_string(path.join("ipc.log"))
            .unwrap()
            .is_empty()
    );
    crate::handlers::clear_logs("legacy-clear", "ipc", &bridge, &state).await;
    let result = handle(
        "ipc_query",
        &json!({"captureSessionId":id,"authToken":"x".repeat(32)}),
        &state,
        &bridge,
    )
    .await
    .unwrap();
    assert_eq!(result["events"].as_array().unwrap().len(), 1);
    state.workflow.set_token(Some("y".repeat(32)));
    assert!(!state.workflow.inspection_authorized(domain));
    let denied = handle(
        "ipc_query",
        &json!({"captureSessionId":id,"authToken":"y".repeat(32)}),
        &state,
        &bridge,
    )
    .await
    .unwrap_err();
    assert_eq!(denied["code"], "capture_not_found");
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn capture_diagnostics_never_release_quarantine_or_trust_correlation() {
    let path = std::env::temp_dir().join(format!(
        "connector-capture-quarantine-{}",
        uuid::Uuid::new_v4()
    ));
    let state = PluginState::new(path.clone()).unwrap();
    let token = "z".repeat(32);
    state.workflow.set_token(Some(token.clone()));
    let domain = state
        .workflow
        .inspection_authorize(&json!({"authToken":token}))
        .unwrap();
    let (id, source) = {
        let mut s = state.capture.store.lock().unwrap();
        s.max_events = 1;
        let source = s.source("main", json!({"windowId":"main","pageEpoch":"p"}));
        let id = s
            .start(domain, "main", CaptureOptions::default(), &source)
            .unwrap();
        (id, source)
    };
    state
        .workflow
        .resources
        .restore_quarantine(vec!["backend".into()]);
    for seq in 1..=3 {
        state.capture.ingest("main",json!({"sourceId":source,"events":[{"sourceSequence":seq,"invocationId":format!("invoke-{seq}"),"command":"business","phase":"succeeded","wallTimeMs":1,"correlation":{"kind":"causal","actionId":"forged"},"businessPersistence":"committed"}]}),&state.workflow);
    }
    let bridge = Bridge::start().unwrap();
    let report = handle(
        "ipc_query",
        &json!({"captureSessionId":id,"authToken":token}),
        &state,
        &bridge,
    )
    .await
    .unwrap();
    assert_eq!(report["events"][0]["correlation"]["kind"], "none");
    assert_eq!(report["events"][0]["businessPersistence"], "unobserved");
    assert!(!report.to_string().contains("forged"));
    let start = handle(
        "ipc_capture",
        &json!({"action":"start","authToken":token}),
        &state,
        &bridge,
    )
    .await
    .unwrap_err();
    assert_eq!(start["code"], "resource_busy");
    assert_eq!(state.workflow.resources.quarantined(), 1);
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[test]
fn capture_retention_shares_workflow_budget_and_releases_on_revocation() {
    let path =
        std::env::temp_dir().join(format!("connector-capture-budget-{}", uuid::Uuid::new_v4()));
    let state = PluginState::new(path.clone()).unwrap();
    let other = state
        .workflow
        .reserve_inspection_memory(48 * 1024 * 1024)
        .unwrap();
    {
        let mut s = state.capture.store.lock().unwrap();
        s.reservation = Some(
            state
                .workflow
                .reserve_inspection_memory(16 * 1024 * 1024)
                .unwrap(),
        );
        let source = s.source("main", json!({"windowId":"main","pageEpoch":"p"}));
        s.start(1, "main", CaptureOptions::default(), &source)
            .unwrap();
    }
    assert!(state.workflow.reserve_inspection_memory(1).is_err());
    state.capture.revoke_all();
    assert!(state.workflow.reserve_inspection_memory(1).is_ok());
    drop(other);
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn capture_background_expiry_releases_budget_without_another_request() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    let path = std::env::temp_dir().join(format!(
        "connector-capture-watchdog-{}",
        uuid::Uuid::new_v4()
    ));
    let state = PluginState::new(path.clone()).unwrap();
    state.workflow.set_token(Some("w".repeat(32)));
    let domain = state
        .workflow
        .inspection_authorize(&json!({"authToken":"w".repeat(32)}))
        .unwrap();
    let other = state
        .workflow
        .reserve_inspection_memory(48 * 1024 * 1024)
        .unwrap();
    {
        let mut s = state.capture.store.lock().unwrap();
        s.session_lifetime = Duration::from_millis(20);
        s.retention = Duration::from_millis(20);
        s.reservation = Some(
            state
                .workflow
                .reserve_inspection_memory(16 * 1024 * 1024)
                .unwrap(),
        );
        let source = s.source("missing", json!({"windowId":"missing","pageEpoch":"p"}));
        s.start(domain, "missing", CaptureOptions::default(), &source)
            .unwrap();
    }
    let bridge = Bridge::start().unwrap();
    state.capture.start_maintenance(&state.workflow, &bridge);
    tokio::time::timeout(Duration::from_secs(2), async {
        while state.capture.maintenance_started.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(state.workflow.reserve_inspection_memory(1).is_ok());
    assert!(
        state
            .capture
            .store
            .lock()
            .unwrap()
            .next_deadline()
            .is_none()
    );
    drop(other);
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn opaque_next_cursor_roundtrips_through_public_schema_and_host_query() {
    let path = std::env::temp_dir().join(format!(
        "connector-capture-cursor-contract-{}",
        uuid::Uuid::new_v4()
    ));
    let state = PluginState::new(path.clone()).unwrap();
    let token = "cursor-contract-fixture-token-32-bytes";
    state.workflow.set_token(Some(token.into()));
    let domain = state
        .workflow
        .inspection_authorize(&json!({"authToken":token}))
        .unwrap();
    let (id, source) = {
        let mut store = state.capture.store.lock().unwrap();
        let source = store.source("main", json!({"windowId":"main","pageEpoch":"page"}));
        let id = store
            .start(domain, "main", CaptureOptions::default(), &source)
            .unwrap();
        (id, source)
    };
    for seq in 1..=2 {
        state.capture.ingest("main",json!({"sourceId":source,"events":[{"sourceSequence":seq,"invocationId":format!("cursor-invocation-{seq}"),"command":"cursor-fixture","wallTimeMs":1,"phase":"started"}]}),&state.workflow);
    }
    let bridge = Bridge::start().unwrap();
    let first = handle(
        "ipc_query",
        &json!({"captureSessionId":id,"authToken":token,"limit":1}),
        &state,
        &bridge,
    )
    .await
    .unwrap();
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    let cursor = first["nextCursor"].clone();
    assert!(cursor.is_string());
    let schema = crate::mcp_tool_schema::tool_definitions()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "ipc_query")
        .unwrap()["inputSchema"]
        .clone();
    assert_eq!(
        schema["properties"]["cursor"]["type"], "string",
        "The public schema must accept the cursor actually returned by ipc_query"
    );
    let second = handle(
        "ipc_query",
        &json!({"captureSessionId":id,"authToken":token,"limit":1,"cursor":cursor}),
        &state,
        &bridge,
    )
    .await
    .unwrap();
    assert_eq!(second["events"].as_array().unwrap().len(), 1);
    assert_ne!(
        first["events"][0]["eventId"],
        second["events"][0]["eventId"]
    );
    assert_eq!(second["events"][0]["invocationId"], "cursor-invocation-2");
    assert!(
        handle(
            "ipc_query",
            &json!({"captureSessionId":id,"authToken":token,"cursor":1}),
            &state,
            &bridge
        )
        .await
        .is_err()
    );
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

fn test_state() -> (PluginState, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("connector-capture-{}", uuid::Uuid::new_v4()));
    (PluginState::new(path.clone()).unwrap(), path)
}

/// A page that does not answer says nothing about the session.
#[tokio::test]
async fn reading_the_status_never_ends_a_session() {
    let (state, path) = test_state();
    let (bridge, _page) = crate::bridge::test_queued_bridge().await;
    let (id, _) = following_session(&state);
    let args = json!({"action":"status","captureSessionId":id});
    for _ in 0..2 {
        let status = handle("ipc_capture", &args, &state, &bridge).await.unwrap();
        assert_eq!(status["desired"], true);
        assert_eq!(status["status"], "active");
        assert_eq!(status["applied"], Value::Null);
        assert_eq!(status["reason"], "window_not_ready");
        assert!(status["message"].is_string());
        assert_eq!(status["hookStatus"]["status"], "unknown");
        assert_eq!(status["hookStatus"]["error"]["code"], "window_not_ready");
    }
    assert!(
        !state.capture.store().follow_wanted("main"),
        "still applied"
    );
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn an_answer_without_events_says_whether_the_page_observes() {
    let (state, path) = test_state();
    let (bridge, _page) = crate::bridge::test_queued_bridge().await;
    let (id, _) = following_session(&state);
    let read = async || {
        let args = json!({"captureSessionId":id});
        let answer = handle("ipc_query", &args, &state, &bridge).await.unwrap();
        assert_eq!(answer["events"], json!([]));
        json!([answer["desired"], answer["applied"], answer["reason"]])
    };
    assert_eq!(read().await, json!([true, null, "window_not_ready"]));
    let args = json!({"action":"stop","captureSessionId":id});
    handle("ipc_capture", &args, &state, &bridge).await.unwrap();
    assert_eq!(read().await, json!([false, false, null]), "not asked again");
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

/// Once the session has ended, nothing would show that calls were missed.
#[tokio::test]
async fn stopping_first_finds_out_whether_calls_were_missed() {
    let (state, path) = test_state();
    let (bridge, _rx) = crate::bridge::test_queued_bridge().await;
    let (id, _) = following_session(&state);
    let asked = std::rc::Rc::new(RefCell::new(Vec::new()));
    let _page = Page::open({
        let asked = asked.clone();
        move |args| {
            asked.borrow_mut().push(args["action"].clone());
            let mut reply =
                json!({"applied": false, "context": {"windowId":"main","pageEpoch":"p"}});
            if args["action"] == "status" {
                reply["reason"] = json!("hook_bypassed");
            } else {
                reply["drainConfirmed"] = args["drain"].clone();
            }
            reply
        }
    });
    let args = json!({"action":"stop","captureSessionId":id});
    for _ in 0..2 {
        let stopped = handle("ipc_capture", &args, &state, &bridge).await.unwrap();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["hookCleanupAcknowledged"], true);
        assert_eq!(stopped["reason"], "hook_bypassed");
        assert!(
            stopped["message"]
                .as_str()
                .unwrap()
                .contains("window.fetch")
        );
        assert_eq!(*asked.borrow(), ["status", "configure"], "only once");
    }
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

/// Reports can fail while the page answers a reader, or hands over the last
/// events of a session.
#[tokio::test]
async fn events_that_are_lost_meanwhile_show_in_the_same_answer() {
    let (state, path) = test_state();
    let (bridge, _rx) = crate::bridge::test_queued_bridge().await;
    let (id, domain) = following_session(&state);
    let (_, source) = state.capture.store().target(&id, domain).unwrap();
    let _page = Page::open(move |args| {
        let stopping = args["action"] != "status";
        json!({
            "applied": !stopping,
            "drainConfirmed": stopping,
            "sourceId": source,
            "droppedEvents": if stopping { 5 } else { 2 },
            "context": {"windowId":"main","pageEpoch":"p"},
        })
    });
    let read = json!({"captureSessionId":id});
    for _ in 0..2 {
        let answer = handle("ipc_query", &read, &state, &bridge).await.unwrap();
        assert_eq!(answer["applied"], true);
        assert_eq!(answer["droppedEvents"], 2, "each is counted once");
    }
    let stop = json!({"action":"stop","captureSessionId":id});
    let stopped = handle("ipc_capture", &stop, &state, &bridge).await.unwrap();
    assert_eq!(stopped["hookCleanupAcknowledged"], true);
    assert_eq!(stopped["droppedEvents"], 5);
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn a_page_that_was_not_told_yet_is_not_said_to_miss_calls() {
    let (state, path) = test_state();
    let (bridge, _rx) = crate::bridge::test_queued_bridge().await;
    let (id, _) = following_session(&state);
    // What the capture script says before anybody has asked for a session.
    let _page = Page::open(|_| json!({"applied": false, "desired": false, "context": null}));
    let (status, query) = (
        json!({"action":"status","captureSessionId":id}),
        json!({"captureSessionId":id}),
    );
    for (tool, args) in [("ipc_capture", status), ("ipc_query", query)] {
        let answer = handle(tool, &args, &state, &bridge).await.unwrap();
        assert_eq!(answer["desired"], true, "{answer}");
        assert_eq!(answer["applied"], Value::Null, "{answer}");
        assert_eq!(answer["reason"], "page_changed", "{answer}");
    }
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn a_new_page_waits_for_the_window_and_a_failure_shows_in_the_status() {
    let (state, path) = test_state();
    let (bridge, _page) = crate::bridge::test_queued_bridge().await;
    let (id, domain) = following_session(&state);
    let problem = || state.capture.store().status(&id, domain).unwrap()["reason"].clone();
    state.capture.window_closed("main");

    let click = LeaseRequest::exclusive(["ui/window/main"]);
    let click = state.workflow.resources.try_acquire(click).unwrap();
    let ready = state.capture.page_changed("main", &state, &bridge);
    let ready = tokio::time::timeout(Duration::from_millis(400), ready);
    let watch = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(problem(), Value::Null, "the click is not over");
        drop(click);
        while problem().is_null() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (gave_up, _) = tokio::join!(ready, watch);
    assert!(gave_up.is_err(), "it goes on trying");
    assert_eq!(problem(), "window_not_ready");
    // Nobody tries any more now. The page could answer, but was told nothing.
    let _page = Page::open(|_| json!({"applied": false, "desired": false, "context": null}));
    let (status, query) = (
        json!({"action":"status","captureSessionId":id}),
        json!({"captureSessionId":id}),
    );
    for (tool, args) in [("ipc_capture", status), ("ipc_query", query)] {
        let answer = handle(tool, &args, &state, &bridge).await.unwrap();
        assert_eq!(answer["desired"], true, "{answer}");
        assert_eq!(answer["applied"], false, "{answer}");
        assert_eq!(answer["reason"], "window_not_ready", "{answer}");
    }
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

#[tokio::test]
async fn starting_waits_for_the_window_and_gives_the_reason_of_the_bridge() {
    let (state, path) = test_state();
    let (bridge, _page) = crate::bridge::test_queued_bridge().await;
    let click = LeaseRequest::exclusive(["ui/window/main"]);
    let click = state.workflow.resources.try_acquire(click).unwrap();
    let args = json!({"action":"start"});
    let start = handle("ipc_capture", &args, &state, &bridge);
    let release = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(click);
    };
    let (refused, _) = tokio::join!(start, release);
    let refused = refused.unwrap_err();
    assert_eq!(refused["code"], "window_not_ready", "{refused}");
    assert!(
        state
            .workflow
            .reserve_inspection_memory(64 * 1024 * 1024)
            .is_ok()
    );
    drop(state);
    let _ = std::fs::remove_dir_all(path);
}

/// A session of `main` that is observing and stays when the page is replaced.
fn following_session(state: &PluginState) -> (String, u64) {
    let domain = state.workflow.inspection_authorize(&json!({})).unwrap();
    let mut store = state.capture.store();
    let source = store.source("main", json!({"windowId":"main","pageEpoch":"p"}));
    let options = CaptureOptions {
        follow_pages: true,
        ..CaptureOptions::default()
    };
    let id = store.start(domain, "main", options, &source).unwrap();
    store.acknowledge_source(&source, None);
    (id, domain)
}
