use crate::handlers::{event_get_captured, ipc_emit_event, ipc_listen};
use crate::identity;
use crate::protocol::{Response, ResponsePayload};
use crate::state::PluginState;
use serde_json::{Value, json};
use std::path::PathBuf;
use tauri::test::{MockRuntime, mock_app};
use tauri::{App, Emitter, EventTarget, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

fn test_state() -> (PluginState, PathBuf) {
    let dir = std::env::temp_dir().join(format!("connector-events-{}", uuid::Uuid::new_v4()));
    (PluginState::new(dir.clone()).unwrap(), dir)
}

/// A window under a label no other test uses: window identities are global.
fn open_window(app: &App<MockRuntime>) -> WebviewWindow<MockRuntime> {
    let label = uuid::Uuid::new_v4().to_string();
    WebviewWindowBuilder::new(app, label, WebviewUrl::default())
        .build()
        .unwrap()
}

fn names(events: &[&str]) -> Vec<String> {
    events.iter().map(|event| event.to_string()).collect()
}

fn ok(response: Response) -> Value {
    match response.payload {
        ResponsePayload::Success { result } => result,
        ResponsePayload::Error { error } => panic!("{error}"),
    }
}

fn refused(response: Response) -> String {
    let outcome = response.outcome.expect("typed outcome");
    let error = outcome.error.unwrap();
    assert_eq!(error.code, "invalid_arguments", "{}", error.message);
    error.message
}

async fn captured(state: &PluginState) -> Value {
    ok(event_get_captured("e", None, None, 100, None, None, state).await)
}

/// The payloads recorded so far, in order.
async fn payloads(state: &PluginState) -> Vec<Value> {
    captured(state).await["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["payload"].clone())
        .collect()
}

#[tokio::test]
async fn an_app_wide_listener_records_every_kind_of_emit_once() {
    let (state, dir) = test_state();
    let app = mock_app();
    let (window, other) = (open_window(&app), open_window(&app));
    let label = window.label();
    let report = state
        .capture
        .listen(app.handle(), &names(&["saved"]), None, &state)
        .unwrap();
    assert_eq!(report["added"], 1);
    assert_eq!(report["listening"], json!(["saved"]));
    assert_eq!(
        report["listeners"],
        json!([{"event": "saved", "windowId": null}])
    );

    app.emit("saved", json!({"from": "app"})).unwrap();
    window.emit("saved", json!({"from": "window"})).unwrap();
    other.emit("saved", json!({"from": "other"})).unwrap();
    for (from, target) in [
        ("label", EventTarget::from(label)),
        ("app target", EventTarget::app()),
        ("window target", EventTarget::window(label)),
        ("webview target", EventTarget::webview(label)),
        ("webview window", EventTarget::webview_window(label)),
    ] {
        app.emit_to(target, "saved", json!({"from": from})).unwrap();
    }
    app.emit_filter("saved", json!({"from": "filter"}), |_| false)
        .unwrap();
    app.emit("unrelated", json!({"from": "another event"}))
        .unwrap();

    let recorded = captured(&state).await;
    let from: Vec<&str> = recorded["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["payload"]["from"].as_str().unwrap())
        .collect();
    assert_eq!(
        from,
        [
            "app",
            "window",
            "other",
            "label",
            "app target",
            "window target",
            "webview target",
            "webview window",
            "filter"
        ]
    );
    assert_eq!(recorded["count"], 9);
    assert_eq!(recorded["listening"], json!(["saved"]));
    let entry = &recorded["entries"][0];
    assert_eq!(entry["event"], "saved");
    assert!(entry["timestamp"].as_u64().unwrap() > 0);
    assert!(entry["window_id"].is_null(), "{entry}");
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_large_payload_is_cut_and_says_how_long_it_was() {
    let (state, dir) = test_state();
    let app = mock_app();
    state
        .capture
        .listen(app.handle(), &names(&["saved"]), None, &state)
        .unwrap();
    // As JSON, a string has two more characters.
    app.emit("saved", "\u{e9}".repeat(4094)).unwrap();
    app.emit("saved", "\u{e9}".repeat(4095)).unwrap();
    app.emit("saved", json!({"rows": vec!["row"; 20_000]}))
        .unwrap();

    let recorded = captured(&state).await;
    let whole = &recorded["entries"][0];
    assert_eq!(whole["payload"], "\u{e9}".repeat(4094));
    assert!(whole.get("payload_truncated").is_none());
    assert!(whole.get("payload_length").is_none());
    for (entry, start, length) in [
        (1, "\"\u{e9}\u{e9}", 4097),
        (2, r#"{"rows":["row","#, 120_010),
    ] {
        let entry = &recorded["entries"][entry];
        let payload = entry["payload"].as_str().unwrap();
        assert!(payload.starts_with(start), "{}", &payload[..40]);
        assert_eq!(payload.chars().count(), 4096);
        assert_eq!(entry["payload_truncated"], true);
        assert_eq!(entry["payload_length"], length);
    }
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_window_listener_records_only_that_window() {
    let (state, dir) = test_state();
    let app = mock_app();
    let (window, other) = (open_window(&app), open_window(&app));
    let (label, handle) = (window.label(), app.handle());
    let report = state
        .capture
        .listen(handle, &names(&["saved"]), Some(label), &state)
        .unwrap();
    assert_eq!(
        report["listeners"],
        json!([{"event": "saved", "windowId": label}])
    );
    app.emit("saved", 1).unwrap();
    app.emit_to(label, "saved", 2).unwrap();
    app.emit_to(other.label(), "saved", 3).unwrap();
    app.emit_to(EventTarget::webview_window(label), "saved", 4)
        .unwrap();
    // Tauri does not give these to a listener of the window; the note says so.
    let note = report["note"].as_str().unwrap();
    for (name, target) in [
        ("EventTarget::Window", EventTarget::window(label)),
        ("EventTarget::Webview", EventTarget::webview(label)),
    ] {
        app.emit_to(target, "saved", "missed").unwrap();
        assert!(note.contains(name), "{note}");
    }
    assert!(note.contains("without a windowId"), "{note}");
    let recorded = captured(&state).await;
    assert_eq!(payloads(&state).await, [1, 2, 4]);
    assert_eq!(recorded["entries"][0]["window_id"], label);

    // The app-wide listener takes over; nothing is recorded by both.
    let report = state
        .capture
        .listen(handle, &names(&["saved"]), None, &state)
        .unwrap();
    assert_eq!(
        report["listeners"],
        json!([{"event": "saved", "windowId": null}])
    );
    let covered = state
        .capture
        .listen(handle, &names(&["saved"]), Some(label), &state)
        .unwrap();
    assert_eq!(covered["added"], 0, "{covered}");
    app.emit("saved", 5).unwrap();
    assert_eq!(payloads(&state).await, [1, 2, 4, 5]);

    let missing = state
        .capture
        .listen(handle, &names(&["saved"]), Some("no-such-window"), &state);
    assert!(missing.unwrap_err().starts_with("window_not_ready: "));
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn starting_twice_records_once_and_stop_ends_what_it_names() {
    let (state, dir) = test_state();
    let app = mock_app();
    let window = open_window(&app);
    let handle = app.handle();
    let both = names(&["saved", "app://closed"]);
    let first = state.capture.listen(handle, &both, None, &state).unwrap();
    assert_eq!(first["added"], 2);
    let second = state.capture.listen(handle, &both, None, &state).unwrap();
    assert_eq!(second["added"], 0);
    let one_name_twice = names(&["opened", "opened"]);
    let third = state
        .capture
        .listen(handle, &one_name_twice, Some(window.label()), &state)
        .unwrap();
    assert_eq!(third["added"], 1, "{third}");
    app.emit("saved", 1).unwrap();
    app.emit("opened", 2).unwrap();
    assert_eq!(payloads(&state).await, [1, 2]);

    let stopped = state
        .capture
        .unlisten(handle, Some(&names(&["saved", "never"])), None);
    assert_eq!(stopped["removed"], 1);
    assert_eq!(stopped["listening"], json!(["app://closed", "opened"]));
    app.emit("saved", 3).unwrap();
    app.emit("app://closed", 4).unwrap();
    assert_eq!(payloads(&state).await, [1, 2, 4]);

    let stopped = state.capture.unlisten(handle, None, Some(window.label()));
    assert_eq!(stopped["listening"], json!(["app://closed"]));
    let stopped = state.capture.unlisten(handle, None, None);
    assert_eq!(stopped["listening"], json!([]));
    assert_eq!(stopped["stopped"], true);
    for event in ["saved", "app://closed", "opened"] {
        app.emit(event, 5).unwrap();
    }
    let after = captured(&state).await;
    assert_eq!(after["count"], 3, "{after}");
    assert_eq!(after["listening"], json!([]));

    let again = state.capture.listen(handle, &both, None, &state).unwrap();
    assert_eq!(again["added"], 2, "stopped events can be started again");
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_closed_window_is_not_reported_as_listening() {
    let (state, dir) = test_state();
    let app = mock_app();
    let window = open_window(&app);
    let label = window.label();
    state
        .capture
        .listen(app.handle(), &names(&["saved"]), Some(label), &state)
        .unwrap();
    assert_eq!(state.capture.listening(), ["saved"]);
    // What the plugin does when a window is destroyed; Tauri drops the
    // listener then. A new window may take the label.
    identity::window_destroyed(label);
    assert!(state.capture.listening().is_empty());
    let report = state
        .capture
        .listen(app.handle(), &names(&["saved"]), Some(label), &state)
        .unwrap();
    assert_eq!(report["added"], 1);
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn reads_filter_on_the_event_itself_not_on_its_payload() {
    let (state, dir) = test_state();
    let app = mock_app();
    let events = names(&["saved", "opened"]);
    state
        .capture
        .listen(app.handle(), &events, None, &state)
        .unwrap();
    let decoy = json!({"timestamp": 5, "event": "opened"});
    app.emit("saved", &decoy).unwrap();
    app.emit("opened", json!({"timestamp": u64::MAX})).unwrap();
    let read = |event, since, mark| event_get_captured("e", event, None, 10, since, mark, &state);

    let opened = ok(read(Some("opened"), None, None).await);
    assert_eq!(opened["count"], 1, "{opened}");
    assert_eq!(opened["entries"][0]["event"], "opened");
    let since = captured(&state).await["entries"][0]["timestamp"]
        .as_u64()
        .unwrap();
    assert_eq!(ok(read(None, Some(since), None).await)["count"], 2);
    let later = ok(read(None, Some(since + 60_000), None).await);
    assert_eq!(later["count"], 0, "{later}");

    state
        .debug_marks
        .lock()
        .await
        .insert("mark".into(), since + 60_000);
    assert_eq!(ok(read(None, None, Some("mark")).await)["count"], 0);
    let unknown = refused(read(None, None, Some("typo")).await);
    assert!(unknown.contains("typo"), "{unknown}");
    refused(event_get_captured("e", None, Some("("), 10, None, None, &state).await);
    refused(read(Some("save*"), None, None).await);
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn wrong_arguments_are_refused_and_start_nothing() {
    let (state, dir) = test_state();
    let bridge = crate::bridge::Bridge::start().unwrap();
    let legal = names(&["saved"]);
    let wildcard = names(&["saved", "error:*"]);
    let empty = names(&[""]);
    for (action, events) in [
        ("start", None),
        ("start", Some(&[][..])),
        ("start", Some(&wildcard[..])),
        ("start", Some(&empty[..])),
        ("stop", Some(&wildcard[..])),
        ("pause", Some(&legal[..])),
    ] {
        let response = ipc_listen("l", action, events, None, None, &state, &bridge).await;
        refused(response);
    }
    for name in ["", "not allowed!", "error:*"] {
        refused(ipc_emit_event("e", name, None, None).await);
    }
    assert!(state.capture.listening().is_empty());
    assert_eq!(bridge.status().await["pending"], 0, "no page is asked");
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}
