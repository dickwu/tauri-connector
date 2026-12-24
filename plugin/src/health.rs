//! Bounded diagnostics deliberately bypass business dispatch and installation.
use crate::{bridge::Bridge, identity};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// A freshly launched app is still loading its first page for this long.
const STARTUP_GRACE_MS: u64 = 15_000;
const STARTING_RETRY_MS: u64 = 250;
/// Longest wait for an IPC call that does nothing.
const IPC_PROBE_MS: u64 = 1_000;

fn process_age_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|now| now.as_millis() as u64)
        .unwrap_or(0)
        .saturating_sub(identity::started_at())
}

/// Classify a completed runtime probe. The runtime is installed lazily, so an
/// absent runtime on a loaded page is the normal cold state, not a fault; a
/// page that is still being parsed is transient and reported as starting. One
/// that only waits for an image can be used, however young the app is.
fn classify_probe(probe: &Value) -> (&'static str, &'static str) {
    if probe["runtime"]["ready"] == true {
        ("responsive", "runtime_responsive")
    } else if !probe["runtime"].is_null() {
        ("unavailable", "runtime_stale")
    } else if probe["readyState"] == "loading" {
        ("starting", "runtime_starting")
    } else {
        ("not_installed", "runtime_not_installed")
    }
}

pub async fn query(bridge: &Bridge, args: &Value) -> Result<Value, String> {
    let fields = args
        .as_object()
        .ok_or("Health arguments must be an object")?;
    if fields
        .keys()
        .any(|key| !["authToken", "windowId", "depth", "timeoutMs"].contains(&key.as_str()))
    {
        return Err("Unknown health argument".into());
    }
    for field in ["windowId", "depth"] {
        if args.get(field).is_some_and(|value| {
            value
                .as_str()
                .is_none_or(|text| text.is_empty() || text.len() > 128)
        }) {
            return Err(format!("{field} must be a bounded nonempty string"));
        }
    }
    let window = args
        .get("windowId")
        .and_then(Value::as_str)
        .unwrap_or("main");
    let depth = args
        .get("depth")
        .and_then(Value::as_str)
        .unwrap_or("runtime");
    if !["transport", "bridge", "runtime"].contains(&depth) {
        return Err("depth must be transport, bridge, or runtime".into());
    }
    let timeout = args
        .get("timeoutMs")
        .map(|value| value.as_u64().ok_or("timeoutMs must be an integer"))
        .transpose()?
        .unwrap_or(2000);
    if !(100..=10000).contains(&timeout) {
        return Err("timeoutMs must be between 100 and 10000".into());
    }
    let start = Instant::now();
    let deadline = start + Duration::from_millis(timeout);
    let mut result = json!({"context":{"appInstanceId":identity::app_instance_id(),"windowId":window},"checks":{"transport":{"status":"responsive","durationMs":0},"bridge":{"status":"not_checked","durationMs":0},"runtime":{"status":"not_checked","durationMs":0},"ipc":{"status":"not_checked","transport":"unknown","durationMs":0}},"conclusion":"transport_responsive","executionReplayed":false,"limitations":["Probe success or timeout does not establish the original operation outcome or a deadlock"]});
    if depth == "transport" {
        return Ok(result);
    }
    let connected = tokio::time::timeout_at(deadline, bridge.bridge_connected(window))
        .await
        .unwrap_or(false);
    let bridge_budget = deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64;
    let bridge_probe = if bridge_budget > 0 {
        tokio::time::timeout_at(deadline, bridge.probe_bridge(window, bridge_budget))
            .await
            .ok()
    } else {
        None
    };
    let bridge_status = match bridge_probe {
        Some(Ok(value)) if value["responsive"] == true => "responsive",
        Some(Ok(_)) | Some(Err(crate::bridge::BridgeError::NotDispatched { .. })) => "unavailable",
        _ => "unresponsive",
    };
    result["checks"]["bridge"] = json!({"status":bridge_status,"connected":connected,"durationMs":start.elapsed().as_millis() as u64});
    result["conclusion"] = json!(format!("bridge_{bridge_status}"));
    if depth == "bridge" {
        note_screen_lock(&mut result);
        return Ok(result);
    }
    let probe_start = Instant::now();
    let budget = deadline.saturating_duration_since(probe_start).as_millis() as u64;
    let probe = if budget > 0 {
        tokio::time::timeout_at(deadline, bridge.probe_runtime(window, budget))
            .await
            .ok()
    } else {
        None
    };
    let mut active_observers = Value::Null;
    let mut input_guard = Value::Null;
    let starting = identity::page_loading(window) || process_age_ms() < STARTUP_GRACE_MS;
    let (status, conclusion) = match probe {
        Some(Ok(probe)) => {
            active_observers = probe["runtime"]["activeObservers"].clone();
            input_guard = probe["runtime"]["inputGuard"].clone();
            if let Some(context) = probe["runtime"].get("context") {
                result["context"] = context.clone();
            }
            classify_probe(&probe)
        }
        Some(Err(crate::bridge::BridgeError::NotDispatched { .. })) if starting => {
            ("starting", "runtime_starting")
        }
        Some(Err(crate::bridge::BridgeError::NotDispatched { .. })) => {
            ("unavailable", "runtime_target_unavailable")
        }
        Some(Err(_)) | None => ("unresponsive", "runtime_probe_not_completed"),
    };
    match conclusion {
        "runtime_starting" => {
            result["retryAfterMs"] = json!(STARTING_RETRY_MS);
            result["note"] = json!(
                "The page is still loading or its bridge has not connected yet; retry shortly"
            );
        }
        "runtime_not_installed" => {
            result["note"] = json!(
                "Normal cold state: the inspection runtime installs on the first inspection command (snapshot, find, locator, screenshot, wait)"
            );
        }
        _ => {}
    }
    result["checks"]["runtime"] =
        json!({"status":status,"durationMs":probe_start.elapsed().as_millis() as u64});
    if matches!(status, "responsive" | "not_installed") {
        result["checks"]["ipc"] = check_ipc(bridge, window, deadline).await;
    }
    result["conclusion"] = json!(conclusion);
    result["diagnostics"] = bridge.runtime_diagnostics();
    result["diagnostics"]["activeObservers"] = active_observers;
    result["diagnostics"]["inputGuard"] = input_guard;
    note_screen_lock(&mut result);
    Ok(result)
}

/// How the page sends its IPC calls now, found out with a call of the
/// connector's own that does nothing. Once Tauri's IPC protocol has failed, a
/// page sends its calls with postMessage for the rest of its life.
async fn check_ipc(bridge: &Bridge, window: &str, deadline: Instant) -> Value {
    let start = Instant::now();
    let budget = (deadline.saturating_duration_since(start).as_millis() as u64).min(IPC_PROBE_MS);
    // The page gives up first, so that its answer still arrives.
    let script = format!(
        "/*__CONNECTOR_IPC_PROBE__*/window.__CONNECTOR_CAPTURE__?.transport({})",
        budget * 3 / 4
    );
    let request_id = uuid::Uuid::new_v4().to_string();
    let call = bridge.execute_js_for_window_with_request_id(&script, budget, window, &request_id);
    let reply = match tokio::time::timeout_at(deadline, call).await {
        Ok(Ok(reply)) => reply,
        _ => json!({"answer": "timeout"}),
    };
    let status = match reply["answer"].as_str() {
        Some("timeout") => "unresponsive",
        Some("unavailable") | None => "unavailable",
        // Even a refusal came back over IPC.
        Some(_) => "responsive",
    };
    let transport = reply["transport"].as_str().unwrap_or("unknown");
    let mut check = json!({"status":status,"transport":transport,"durationMs":start.elapsed().as_millis() as u64});
    if transport == "post_message" {
        check["note"] = json!(
            "Tauri's IPC protocol failed in this page, so it sends its calls with postMessage: slower, and invisible to ipc_monitor and ipc_capture. Usually connect-src in the app's Content Security Policy lacks `ipc: http://ipc.localhost`, or a command returned text that is not JSON with `tauri::ipc::Response`"
        );
    }
    check
}

/// Report the screen lock, and when the page did not answer while locked,
/// conclude `screen_locked`: WebKit throttles a locked session's webviews,
/// so the app is alive (transport answered) rather than dead.
fn note_screen_lock(result: &mut Value) {
    let locked = connector_client::screen::screen_locked();
    result["screenLocked"] = json!(locked);
    let silent = matches!(
        result["conclusion"].as_str(),
        Some(
            "bridge_unresponsive"
                | "bridge_unavailable"
                | "runtime_probe_not_completed"
                | "runtime_target_unavailable"
        )
    );
    if locked == Some(true) && silent {
        result["pageConclusion"] = result["conclusion"].clone();
        result["conclusion"] = json!(connector_client::screen::SCREEN_LOCKED);
        result["note"] = json!(connector_client::screen::SCREEN_LOCKED_NOTE);
        result["retryAfterMs"] = json!(STARTING_RETRY_MS);
    }
}

#[cfg(test)]
mod tests {
    use super::{Instant, check_ipc, classify_probe, note_screen_lock};
    use connector_client::screen::force_screen_locked;
    use serde_json::{Value, json};
    use std::time::Duration;

    /// The IPC check of a page that answers with `page`, or not at all.
    async fn ipc_check(page: Option<Value>) -> Value {
        let (bridge, mut rx) = crate::bridge::test_queued_bridge().await;
        let answers = async {
            while let Some(sent) = rx.recv().await {
                let sent: Value = serde_json::from_str(&sent).unwrap();
                let asked = sent["script"].as_str().unwrap().contains("transport(");
                let result = if asked { page.clone() } else { Some(json!(1)) };
                if let Some(result) = result {
                    let reply = json!({"id": sent["id"], "result": result});
                    crate::bridge::test_page_message(&bridge, reply).await;
                }
            }
        };
        let deadline = Instant::now() + Duration::from_millis(300);
        tokio::select! {
            check = check_ipc(&bridge, "main", deadline) => check,
            () = answers => unreachable!(),
        }
    }

    #[tokio::test]
    async fn the_ipc_check_says_how_the_page_sends_its_calls() {
        for (transport, answer, status) in [
            ("custom_protocol", "confirmed", "responsive"),
            ("custom_protocol", "refused", "responsive"),
            ("post_message", "confirmed", "responsive"),
            ("unknown", "timeout", "unresponsive"),
        ] {
            let page = json!({"transport": transport, "answer": answer});
            let check = ipc_check(Some(page)).await;
            assert_eq!(check["status"], status, "{check}");
            assert_eq!(check["transport"], transport, "{check}");
            let note = check["note"].as_str().unwrap_or_default();
            assert_eq!(note.contains("connect-src"), transport == "post_message");
        }
        // A page without the connector's script, and one that is busy.
        for (page, status) in [(Some(Value::Null), "unavailable"), (None, "unresponsive")] {
            let started = Instant::now();
            let check = ipc_check(page).await;
            assert_eq!(check["status"], status, "{check}");
            assert_eq!(check["transport"], "unknown", "{check}");
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }

    #[test]
    fn a_silent_page_on_a_locked_screen_is_throttled_not_dead() {
        force_screen_locked(Some(Some(true)));
        let mut result = json!({"conclusion":"runtime_probe_not_completed"});
        note_screen_lock(&mut result);
        assert_eq!(result["conclusion"], "screen_locked");
        assert_eq!(result["pageConclusion"], "runtime_probe_not_completed");
        assert_eq!(result["screenLocked"], true);
        let mut healthy = json!({"conclusion":"runtime_ready"});
        note_screen_lock(&mut healthy);
        assert_eq!(healthy["conclusion"], "runtime_ready");
        force_screen_locked(Some(Some(false)));
        let mut unlocked = json!({"conclusion":"runtime_probe_not_completed"});
        note_screen_lock(&mut unlocked);
        assert_eq!(unlocked["conclusion"], "runtime_probe_not_completed");
        assert_eq!(unlocked["screenLocked"], false);
        force_screen_locked(None);
    }

    #[test]
    fn a_page_without_the_runtime_is_starting_only_while_it_is_parsed() {
        for (ready_state, expected) in [
            ("loading", ("starting", "runtime_starting")),
            // Its last image may never arrive.
            ("interactive", ("not_installed", "runtime_not_installed")),
            ("complete", ("not_installed", "runtime_not_installed")),
        ] {
            let probe = json!({"available":false,"readyState":ready_state,"runtime":null});
            assert_eq!(classify_probe(&probe), expected, "{ready_state}");
        }
    }

    #[test]
    fn ready_and_stale_runtimes_keep_their_conclusions() {
        assert_eq!(
            classify_probe(&json!({"runtime":{"ready":true}})).1,
            "runtime_responsive"
        );
        assert_eq!(
            classify_probe(&json!({"runtime":{"ready":false}})).1,
            "runtime_stale"
        );
    }
}
