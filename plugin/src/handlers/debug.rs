//! Combined diagnostics: `debug_snapshot` and `act_and_verify`.

use super::*;
use crate::state::LogSource;
use connector_client::inspection::MCP_IMAGE_MAX_BYTES;
use connector_client::outcome::ExecutionStatus;

/// Format and quality a plain `webview_screenshot` has. A PNG of a large window
/// must be scaled down much further to fit into `MCP_IMAGE_MAX_BYTES`.
const SCREENSHOT_FORMAT: (&str, u8) = ("jpeg", 80);

#[allow(clippy::too_many_arguments)]
pub async fn debug_snapshot(
    id: &str,
    window_id: &str,
    include_dom: bool,
    include_screenshot: bool,
    include_logs: bool,
    include_ipc: bool,
    include_events: bool,
    include_runtime: bool,
    since: Option<u64>,
    since_mark: Option<&str>,
    max_tokens: Option<u64>,
    screenshot_name_hint: Option<&str>,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    let since = match resolve_since_mark(state, since, since_mark).await {
        Ok(since) => since,
        Err(message) => {
            return Response::not_dispatched(id.to_string(), "invalid_arguments", message);
        }
    };
    let mut out = serde_json::json!({
        "timestampMs": now_ms(),
        "bridge": bridge.status().await,
        "windowId": window_id,
    });

    if let Some(obj) = out.as_object_mut() {
        if let Some(app) = app {
            obj.insert("app".to_string(), backend_state_value(app));
        }
        if include_dom {
            let dom = dom_snapshot(
                id,
                "ai",
                None,
                None,
                None,
                max_tokens.or(Some(4000)),
                true,
                true,
                false,
                // The text shows the refs, and the host keeps what they mean.
                false,
                None,
                window_id,
                bridge,
                state,
            )
            .await;
            obj.insert("dom".to_string(), response_to_value(dom));
        }
        if include_screenshot {
            let (format, quality) = SCREENSHOT_FORMAT;
            let shot = crate::screenshot::legacy::screenshot(
                id,
                format,
                quality,
                None,
                window_id,
                bridge,
                app,
                state,
                true,
                None,
                screenshot_name_hint.or(Some("debug-snapshot")),
                false,
                None,
                false,
                Some(MCP_IMAGE_MAX_BYTES),
            )
            .await;
            obj.insert("screenshot".to_string(), response_to_value(shot));
        }
        if include_logs {
            obj.insert(
                "logs".to_string(),
                response_to_value(
                    read_console(
                        id,
                        100,
                        LogFilter {
                            since,
                            levels: Some(vec!["error".into(), "warn".into()]),
                            window_id: Some(window_id.to_string()),
                            ..Default::default()
                        },
                        window_id,
                        bridge,
                        state,
                    )
                    .await,
                ),
            );
        }
        if include_ipc {
            obj.insert(
                "ipc".to_string(),
                response_to_value(ipc_get_captured(id, None, None, 100, since, None, state).await),
            );
        }
        if include_events {
            obj.insert(
                "events".to_string(),
                response_to_value(
                    event_get_captured(id, None, None, 100, since, None, state).await,
                ),
            );
        }
        if include_runtime {
            obj.insert(
                "runtime".to_string(),
                response_to_value(
                    runtime_get_captured(
                        id,
                        None,
                        None,
                        None,
                        since,
                        None,
                        100,
                        Some(window_id),
                        state,
                    )
                    .await,
                ),
            );
        }
    }

    Response::success(id.to_string(), out)
}

#[allow(clippy::too_many_arguments)]
pub async fn webview_act_and_verify(
    id: &str,
    action: &str,
    selector: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
    target_selector: Option<&str>,
    wait_for_selector: Option<&str>,
    wait_for_text: Option<&str>,
    timeout: u64,
    verify_dom: bool,
    verify_screenshot: bool,
    include_logs: bool,
    include_ipc: bool,
    include_runtime: bool,
    window_id: &str,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
) -> Response {
    let awaits = wait_for_selector.is_some() || wait_for_text.is_some();
    let check_wait = async |timeout| {
        let response = wait_for(
            id,
            wait_for_selector,
            "css",
            wait_for_text,
            None,
            None,
            None,
            None,
            timeout,
            window_id,
            bridge,
            state,
        );
        response.await.into_outcome("webview_wait_for")
    };
    if awaits {
        // Look once now. The action cannot be taken back when its condition
        // turns out to be one that nobody can check.
        let mut look = check_wait(0).await;
        if let Some(error) = &mut look.error
            && matches!(&*error.code, "invalid_arguments" | "ref_not_cached")
        {
            error.message = format!(
                "The action did not run, because its wait condition cannot be checked: {}",
                error.message
            );
            return Response::outcome_error(id.to_string(), look);
        }
    }

    let mark = debug_mark(id, Some("act-and-verify"), state).await;
    let mark_value = response_to_value(mark);
    let since = mark_value
        .get("timestampMs")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(now_ms);

    let action_result = match action {
        "fill" | "type" | "press" => {
            targeted_input(
                id, action, selector, text, key, None, window_id, bridge, state,
            )
            .await
        }
        "drag" => {
            drag(
                id,
                selector,
                "css",
                None,
                None,
                target_selector,
                None,
                None,
                10,
                300,
                "auto",
                window_id,
                bridge,
                state,
            )
            .await
        }
        _ => {
            interact(
                id, action, selector, "css", None, None, None, None, None, window_id, bridge, state,
            )
            .await
        }
    };

    let mut outcome = action_result.into_outcome("webview_interact");
    if (outcome.error.as_ref()).is_some_and(|error| error.code == "invalid_arguments") {
        // Nothing ran, so there is nothing to look at.
        return Response::outcome_error(id.to_string(), outcome);
    }
    let action_value = outcome.data.clone();
    let acted = outcome.is_success(false);
    let mut suggestions = Vec::new();
    match outcome.execution {
        ExecutionStatus::NotDispatched => suggestions.push(
            "The action did not run. If its target was not found, take a new webview_dom_snapshot and check the selector or ref.",
        ),
        ExecutionStatus::OutcomeUnknown => suggestions.push(
            "The page did not confirm the action, so it may have run. Check the app before repeating it.",
        ),
        _ if !acted => suggestions.push(
            "Action failed; re-run webview_dom_snapshot and verify the selector/ref.",
        ),
        _ => {}
    }

    let wait_outcome = if acted && awaits {
        Some(check_wait(timeout).await)
    } else {
        None
    };
    if let Some(wait) = &wait_outcome {
        verify_with(&mut outcome, wait);
        match outcome.verification {
            VerificationStatus::Passed => {}
            VerificationStatus::Failed => {
                suggestions.push("Wait condition did not pass before timeout.")
            }
            _ => suggestions.push(
                "The wait condition could not be checked. Look at waitOutcome, then check the result yourself.",
            ),
        }
    }

    let snapshot = debug_snapshot(
        id,
        window_id,
        verify_dom,
        verify_screenshot,
        include_logs,
        include_ipc,
        false,
        include_runtime,
        Some(since),
        None,
        Some(4000),
        Some("act-and-verify"),
        bridge,
        app,
        state,
    )
    .await;
    let mut snapshot = response_to_value(snapshot);
    let screenshot = snapshot
        .as_object_mut()
        .and_then(|parts| parts.remove("screenshot"));

    if include_runtime && runtime_error_since(since, window_id, state).await {
        suggestions
            .push("Runtime errors were captured; inspect runtime_get_captured with level error.");
    }

    let wait_result = wait_outcome.as_ref().map_or_else(
        || serde_json::json!({"skipped": true}),
        |wait| wait.data.clone(),
    );
    outcome.data = serde_json::json!({
        "verdict": verdict(&outcome, wait_outcome.as_ref()),
        "mark": mark_value,
        "actionResult": action_value,
        "waitResult": wait_result,
        "waitOutcome": wait_outcome,
        "snapshot": snapshot,
        "suggestions": suggestions,
    });
    // MCP servers find an image only here or one level down.
    if let Some(screenshot) = screenshot {
        outcome.data["screenshot"] = screenshot;
    }
    Response::with_outcome(id.to_string(), outcome)
}

/// Add the result of the wait to the action's outcome. Only a wait that timed
/// out says that the condition is false; one that broke off says nothing.
fn verify_with(outcome: &mut ExecutionOutcome, wait: &ExecutionOutcome) {
    if wait.is_success(true) {
        outcome.verification = VerificationStatus::Passed;
        return;
    }
    let (code, reason) = wait
        .error
        .as_ref()
        .map_or(("", ""), |error| (&*error.code, &*error.message));
    let (verification, code, message) = if code == "condition_timeout" {
        (
            VerificationStatus::Failed,
            "postcondition_failed",
            "Action completed but its wait condition did not pass".to_string(),
        )
    } else {
        (
            VerificationStatus::Inconclusive,
            "observation_failed",
            format!("Action completed but its wait condition could not be checked: {reason}"),
        )
    };
    outcome.verification = verification;
    outcome.error = Some(WorkflowError::new(code, "verifying", message));
}

/// `passed`: the wait condition came true. `failed`: the action failed or did
/// not run, or what it should cause did not happen. Otherwise `inconclusive`.
fn verdict(outcome: &ExecutionOutcome, wait: Option<&ExecutionOutcome>) -> &'static str {
    if wait.is_some_and(|wait| wait.is_success(true)) {
        "passed"
    } else if matches!(
        outcome.execution,
        ExecutionStatus::Failed | ExecutionStatus::NotDispatched
    ) || outcome.verification == VerificationStatus::Failed
    {
        "failed"
    } else {
        "inconclusive"
    }
}

/// Whether the page recorded a runtime error, not just a navigation or a
/// request with an error status.
async fn runtime_error_since(since: u64, window_id: &str, state: &PluginState) -> bool {
    let filter = LogFilter {
        since: Some(since),
        levels: Some(vec!["error".into()]),
        window_id: Some(window_id.to_string()),
        ..Default::default()
    };
    let errors = state
        .read_log(LogSource::Runtime, 1, move |line| filter.keep(line))
        .await;
    !errors.entries.is_empty()
}

fn response_to_value(response: Response) -> serde_json::Value {
    let outcome = response.outcome;
    match response.payload {
        ResponsePayload::Success { result } => result,
        ResponsePayload::Error { error } => {
            serde_json::json!({ "error": error, "outcome": outcome })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Command;
    use crate::state::{LogEntry, RuntimeEntry};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    fn test_state() -> (PluginState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("connector-debug-{}", uuid::Uuid::new_v4()));
        (PluginState::new(dir.clone()).unwrap(), dir)
    }

    /// What the page does and answers. `recorded` is logged when it acts, with
    /// the time of that moment.
    struct Page {
        act: Value,
        wait: Value,
        recorded: Option<RuntimeEntry>,
    }

    impl Page {
        fn acting() -> Self {
            Self {
                act: json!({"action": "click", "tag": "button"}),
                wait: json!({"found": true}),
                recorded: None,
            }
        }

        /// Serve `main` with this page. Returns the scripts it was sent too.
        async fn serve(self, state: &PluginState) -> (Bridge, Arc<Mutex<Vec<String>>>) {
            let (bridge, mut commands) = crate::bridge::test_queued_bridge().await;
            let sent = Arc::new(Mutex::new(Vec::new()));
            let (page, log, state) = (bridge.clone(), sent.clone(), state.clone());
            let mut recorded = self.recorded;
            tokio::spawn(async move {
                while let Some(command) = commands.recv().await {
                    let command: Value = serde_json::from_str(&command).unwrap();
                    let script = command["script"].as_str().unwrap().to_string();
                    let result = if script.contains("__CONNECTOR_TAKE_LOGS__") {
                        json!([])
                    } else if script.contains("connectorWait") {
                        self.wait.clone()
                    } else {
                        if let Some(entry) = recorded.take() {
                            let timestamp = now_ms();
                            state
                                .push_runtime(RuntimeEntry { timestamp, ..entry })
                                .await;
                        }
                        self.act.clone()
                    };
                    log.lock().unwrap().push(script);
                    let reply = json!({"id": command["id"], "result": result});
                    crate::bridge::test_page_message(&page, reply).await;
                }
            });
            (bridge, sent)
        }
    }

    /// The scripts that only look at the wait condition, and the others.
    fn looks_and_others(sent: &Mutex<Vec<String>>) -> (usize, usize) {
        let sent = sent.lock().unwrap();
        let looks = sent
            .iter()
            .filter(|script| script.contains("connectorWait"))
            .count();
        (looks, sent.len() - looks)
    }

    async fn act(
        action: &str,
        wait_for: Option<&str>,
        verify_screenshot: bool,
        bridge: &Bridge,
        state: &PluginState,
    ) -> Response {
        webview_act_and_verify(
            "act",
            action,
            Some("#save"),
            None,
            None,
            Some("#target"),
            wait_for,
            None,
            50,
            false,
            verify_screenshot,
            false,
            false,
            true,
            "main",
            bridge,
            None,
            state,
        )
        .await
    }

    #[tokio::test]
    async fn an_action_without_a_target_did_not_run_and_nothing_is_awaited() {
        for action in ["click", "drag"] {
            let (state, dir) = test_state();
            let page = Page {
                act: json!({
                    "error": "Element not found",
                    "code": "target_not_found",
                    "dispatched": false,
                }),
                ..Page::acting()
            };
            let (bridge, sent) = page.serve(&state).await;
            let response = act(action, Some("#receipt"), false, &bridge, &state).await;
            assert!(!response.requires_quarantine(), "{action}");
            let outcome = response.into_outcome("webview_act_and_verify");
            assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
            assert_eq!(outcome.effect, EffectStatus::None);
            assert_eq!(outcome.error.unwrap().code, "target_not_found");
            assert_eq!(outcome.data["verdict"], "failed");
            assert_eq!(outcome.data["waitResult"], json!({"skipped": true}));
            let advice = outcome.data["suggestions"][0].as_str().unwrap();
            assert!(advice.contains("did not run"), "{advice}");
            assert_eq!(looks_and_others(&sent), (1, 1), "none after the action");
            drop(state);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn an_action_that_failed_halfway_is_a_failure_that_may_have_had_effects() {
        for action in ["click", "drag"] {
            let (state, dir) = test_state();
            let page = Page {
                act: json!({
                    "error": "The element was not dropped",
                    "code": "postcondition_failed",
                    "dispatched": true,
                }),
                ..Page::acting()
            };
            let (bridge, sent) = page.serve(&state).await;
            let response = act(action, Some("#receipt"), false, &bridge, &state).await;
            assert!(!response.requires_quarantine(), "{action}");
            let outcome = response.into_outcome("webview_act_and_verify");
            assert_eq!(outcome.execution, ExecutionStatus::Failed, "{action}");
            assert_eq!(outcome.effect, EffectStatus::Possible);
            assert_eq!(outcome.error.unwrap().code, "postcondition_failed");
            assert_eq!(outcome.data["verdict"], "failed");
            assert_eq!(outcome.data["waitResult"], json!({"skipped": true}));
            assert_eq!(looks_and_others(&sent), (1, 1), "none after the action");
            drop(state);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_screenshot_has_the_format_of_a_plain_one() {
        let plain = serde_json::from_value(json!({"type": "screenshot"})).unwrap();
        let Command::Screenshot {
            format, quality, ..
        } = plain
        else {
            panic!("another command");
        };
        assert_eq!(SCREENSHOT_FORMAT, (&*format, quality));
    }

    #[tokio::test]
    async fn the_look_before_the_action_does_not_wait() {
        let (state, dir) = test_state();
        let (bridge, sent) = Page::acting().serve(&state).await;
        act("click", Some("#receipt"), false, &bridge, &state).await;
        let sent = sent.lock().unwrap();
        let [look, action, wait] = &sent[..] else {
            panic!("{sent:?}");
        };
        assert!(!action.contains("connectorWait"));
        // The bridge puts its own check in front, which may have a time in it.
        let [look, wait] = [look, wait].map(|script| script.split_once("connectorText").unwrap().1);
        assert!(look.contains(", 0);"), "{look}");
        assert_eq!(look.replace(", 0);", ", 50);"), wait);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_verdict_tells_a_false_condition_from_one_that_was_not_checked() {
        for (wait, verdict, code) in [
            (json!({"found": true}), "passed", None),
            (
                json!({"found": false, "timeout": true}),
                "failed",
                Some("postcondition_failed"),
            ),
            (
                json!({"found": false, "error": "the condition threw"}),
                "inconclusive",
                Some("observation_failed"),
            ),
        ] {
            let (state, dir) = test_state();
            let (bridge, _) = Page {
                wait,
                ..Page::acting()
            }
            .serve(&state)
            .await;
            let response = act("click", Some("#receipt"), false, &bridge, &state).await;
            let outcome = response.into_outcome("webview_act_and_verify");
            assert_eq!(outcome.execution, ExecutionStatus::Completed);
            assert_eq!(outcome.data["verdict"], verdict);
            assert_eq!(outcome.error.as_ref().map(|e| &*e.code), code);
            assert_eq!(outcome.data["actionResult"]["tag"], "button");
            drop(state);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn an_action_the_page_never_confirmed_neither_passed_nor_failed() {
        let lost = WorkflowError::new("outcome_unknown", "dispatching", "the page went away");
        assert_eq!(
            verdict(&ExecutionOutcome::unknown(lost), None),
            "inconclusive"
        );
    }

    #[tokio::test]
    async fn only_entries_of_level_error_are_runtime_errors() {
        for (kind, level, is_error) in [
            ("navigation", "info", false),
            ("network", "warn", false),
            ("window_error", "error", true),
        ] {
            let (state, dir) = test_state();
            let page = Page {
                recorded: Some(RuntimeEntry {
                    kind: kind.into(),
                    level: level.into(),
                    message: String::new(),
                    timestamp: 0,
                    window_id: "main".into(),
                    data: Value::Null,
                }),
                ..Page::acting()
            };
            let (bridge, _) = page.serve(&state).await;
            let response = act("click", None, false, &bridge, &state).await;
            let data = response.into_outcome("webview_act_and_verify").data;
            assert_eq!(data["snapshot"]["runtime"]["count"], 1, "{data}");
            let suggestions = data["suggestions"].to_string();
            assert_eq!(suggestions.contains("Runtime errors"), is_error, "{kind}");
            assert_eq!(data["verdict"], "inconclusive", "no condition was given");
            drop(state);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn refused_arguments_are_returned_without_collecting_evidence() {
        let (state, dir) = test_state();
        let (bridge, sent) = Page::acting().serve(&state).await;
        let response = act("clik", Some("#receipt"), true, &bridge, &state).await;
        let outcome = response.outcome.unwrap();
        assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
        assert!(outcome.error.unwrap().message.contains("clik"));
        assert!(outcome.data.is_null(), "{}", outcome.data);
        assert_eq!(looks_and_others(&sent), (1, 0));
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_action_does_not_run_if_its_wait_condition_cannot_be_checked() {
        for (wait_for, code, looks) in [
            ("", "invalid_arguments", 0),
            ("@e99", "ref_not_cached", 0),
            // Only the page can tell.
            ("div:contains('Saved')", "invalid_arguments", 1),
        ] {
            let (state, dir) = test_state();
            let page = Page {
                wait: json!({
                    "found": false,
                    "code": "invalid_arguments",
                    "error": "Invalid css selector",
                    "dispatched": false,
                }),
                ..Page::acting()
            };
            let (bridge, sent) = page.serve(&state).await;
            let response = act("click", Some(wait_for), true, &bridge, &state).await;
            let outcome = response.into_outcome("webview_act_and_verify");
            assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
            let error = outcome.error.unwrap();
            assert_eq!(error.code, code, "{wait_for:?}");
            assert!(error.message.starts_with("The action did not run"));
            assert_eq!(looks_and_others(&sent), (looks, 0), "{wait_for:?}");
            assert!(state.debug_marks.lock().await.is_empty());
            drop(state);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn the_screenshot_is_where_mcp_servers_look_for_images() {
        let (state, dir) = test_state();
        let (bridge, _) = Page::acting().serve(&state).await;
        let response = act("click", None, true, &bridge, &state).await;
        let mut data = response.into_outcome("webview_act_and_verify").data;
        assert!(data["snapshot"].get("screenshot").is_none(), "{data}");
        // No app, no picture: only the report of the failure. A picture would
        // be in the same place.
        assert!(data["screenshot"].is_object(), "{data}");
        data["screenshot"] = json!({"mimeType": "image/png", "base64": "iVBORw0KGgo="});
        let images = connector_client::inspection::lift_images(&mut data);
        assert_eq!(images.len(), 1, "{data}");
        assert!(!data.to_string().contains("base64"), "{data}");
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_mark_scopes_the_logs_of_a_debug_snapshot() {
        let (state, dir) = test_state();
        let (bridge, _) = Page::acting().serve(&state).await;
        let snapshot = async |mark| {
            debug_snapshot(
                "d",
                "main",
                false,
                false,
                true,
                false,
                false,
                false,
                None,
                Some(mark),
                None,
                None,
                &bridge,
                None,
                &state,
            )
            .await
        };
        let mark = response_to_value(debug_mark("m", None, &state).await);
        let at = mark["timestampMs"].as_u64().unwrap();
        let entry = |message: &str, timestamp| LogEntry {
            level: "error".into(),
            message: message.into(),
            timestamp,
            window_id: "main".into(),
        };
        state
            .push_logs(vec![entry("before", at - 1), entry("after", at)])
            .await;
        let id = mark["markId"].as_str().unwrap();
        let data = response_to_value(snapshot(id).await);
        assert_eq!(data["logs"]["count"], 1, "{data}");
        assert_eq!(data["logs"]["logs"][0]["message"], "after");

        let refused = snapshot("mark_1_typo").await.outcome.unwrap();
        assert_eq!(refused.execution, ExecutionStatus::NotDispatched);
        let error = refused.error.unwrap();
        assert_eq!(error.code, "invalid_arguments");
        assert!(error.message.contains(id), "{error}");
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
