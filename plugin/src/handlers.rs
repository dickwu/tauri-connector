//! Command handlers for all supported operations.

use crate::bridge::{Bridge, BridgeError};
use crate::protocol::{
    AppInfo, BackendState, EnvInfo, Response, ResponsePayload, TauriInfo, WindowEntry,
};
use crate::state::{DomEntry, PluginState, RefEntry, RefMap, SnapshotMeta};
use connector_client::outcome::{
    EffectStatus, ExecutionOutcome, VerificationStatus, WorkflowError,
};
use regex::Regex;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use tauri::{Emitter, Manager};

mod debug;
mod eval;
mod interact;
mod ipc;
mod logs;
mod snapshot;
mod window;
pub use debug::*;
pub use eval::*;
pub use interact::*;
pub use ipc::*;
pub use logs::*;
pub use snapshot::*;
pub use window::*;

pub(crate) fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Argument errors of a command that can be told without the app, so a
/// malformed request does not first wait for a busy window. Handlers check the
/// rest themselves.
pub(crate) fn preflight_error(tool: &str, args: &serde_json::Value) -> Option<String> {
    let text = |key: &str| args.get(key).and_then(serde_json::Value::as_str);
    match tool {
        "webview_interact" if text("action") == Some("drag") => {
            validate_drag_strategy(text("drag_strategy")?).err()
        }
        "ipc_monitor" => match text("action").unwrap_or_default() {
            "start" | "stop" => None,
            other => Some(format!("Unknown action: {other}. Use: start, stop")),
        },
        "webview_search_snapshot" => Regex::new(text("pattern")?)
            .err()
            .map(|error| format!("Invalid regex: {error}")),
        _ => None,
    }
}

pub(crate) fn parse_ref(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix('@') {
        return Some(rest.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("ref=") {
        return Some(rest.to_string());
    }
    if trimmed.starts_with('e')
        && trimmed.len() > 1
        && trimmed[1..].chars().all(|c| c.is_ascii_digit())
    {
        return Some(trimmed.to_string());
    }
    None
}

/// The cached entry of a ref, or `None` for a plain selector. `Err` always
/// means `ref_not_cached`: nothing ran, and the plugin has no such ref.
/// Released CLIs recognise these texts and retry with a selector they stored.
pub(crate) async fn cached_ref(
    state: &PluginState,
    window_id: &str,
    selector_or_ref: &str,
) -> Result<Option<(String, RefEntry, Option<String>, u64)>, String> {
    let Some(ref_id) = parse_ref(selector_or_ref) else {
        return Ok(None);
    };
    let Some(entry) = state.get_dom(window_id).await else {
        return Err(format!(
            "No snapshot refs cached for window '{window_id}'. Run webview_dom_snapshot(mode:'ai') again."
        ));
    };
    let Some(ref_entry) = entry.refs.get(&ref_id).cloned() else {
        return Err(format!(
            "Could not resolve ref={ref_id} in window {window_id}; run snapshot again."
        ));
    };
    let age = now_ms().saturating_sub(entry.timestamp);
    Ok(Some((ref_id, ref_entry, entry.snapshot_id, age)))
}

pub(crate) fn ref_resolver_block(var_name: &str, ref_id: &str, entry: &RefEntry) -> String {
    if let Some(identity) = &entry.identity {
        let identity = js_string(identity);
        return format!(
            "let {var_name} = window.__CONNECTOR_SEMANTIC__?.resolveRef({identity}) || null;"
        );
    }
    let ref_id_js = js_string(ref_id);
    let selector_js = js_string(&entry.selector);
    let name_js = js_string(&entry.name);
    let tag_js = js_string(&entry.tag);
    let role_js = js_string(entry.role.as_deref().unwrap_or(""));
    format!(
        r#"
        let {var_name} = null;
        {{
        const __ref = {ref_id_js};
        const __selector = {selector_js};
        const __name = {name_js};
        const __tag = {tag_js};
        const __role = {role_js};
        try {{ {var_name} = document.querySelector('[data-connector-ref="' + CSS.escape(__ref) + '"]'); }} catch (_) {{}}
        if (!{var_name} && __selector) {{
            try {{ {var_name} = document.querySelector(__selector); }} catch (_) {{}}
        }}
        if (!{var_name} && __tag) {{
            const candidates = document.querySelectorAll(__tag);
            for (const c of candidates) {{
                const al = c.getAttribute('aria-label') || '';
                const placeholder = c.getAttribute('placeholder') || '';
                const text = (c.textContent || '').trim().substring(0, 120);
                if (__name && (al.includes(__name) || placeholder.includes(__name) || text.includes(__name))) {{
                    {var_name} = c; break;
                }}
            }}
        }}
        if (!{var_name} && __role) {{
            const candidates = document.querySelectorAll('[role="' + CSS.escape(__role) + '"]');
            for (const c of candidates) {{
                const al = c.getAttribute('aria-label') || '';
                const text = (c.textContent || '').trim().substring(0, 120);
                if (__name && (al.includes(__name) || text.includes(__name))) {{
                    {var_name} = c; break;
                }}
            }}
        }}
        }}
        if ({var_name} && !{var_name}.isConnected) {var_name} = null;
        "#
    )
}

const TEXT_JS: &str = include_str!("../js/text.js");

/// Page code that binds `var_name` to the element of a ref or a CSS selector,
/// or returns a failure with a `code`. `Err` as for [`cached_ref`].
pub(crate) async fn resolver_block(
    state: &PluginState,
    window_id: &str,
    selector: &str,
    var_name: &str,
) -> Result<String, String> {
    if let Some((ref_id, entry, snapshot_id, snapshot_age_ms)) =
        cached_ref(state, window_id, selector).await?
    {
        let block = ref_resolver_block(var_name, &ref_id, &entry);
        let error = serde_json::json!({
            "error": format!("ref={ref_id} no longer matches an element in window {window_id}; run snapshot again."),
            "code": "stale_ref",
            "dispatched": false,
            "staleRef": true,
            "snapshotId": snapshot_id,
            "snapshotAgeMs": snapshot_age_ms,
            "suggestion": "Run webview_dom_snapshot(mode:'ai') again, then retry with the new ref."
        });
        return Ok(format!(
            r#"{block}
            if (!{var_name}) return {error};"#
        ));
    }

    let selector = js_string(selector);
    Ok(format!(
        "const {var_name} = document.querySelector({selector}); if (!{var_name}) return {{ error: 'Element not found', code: 'target_not_found', dispatched: false, selector: {selector} }};"
    ))
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn bridge_error_outcome(error: BridgeError) -> ExecutionOutcome {
    let request_id = error.request_id().to_string();
    let dispatched = error.is_dispatched();
    let mut outcome = match error {
        // Nothing reached the page, so a retry is never a replay.
        BridgeError::NotDispatched { reason, .. } => {
            let mut code = not_dispatched_code(&reason);
            let reason = match connector_client::screen::locked_note() {
                // A locked screen hides and throttles the webview: name the
                // cause instead of implying a dead or missing page.
                Some(note) => {
                    if matches!(
                        code,
                        "window_not_visible" | "bridge_not_connected" | "screen_locked"
                    ) {
                        code = connector_client::screen::SCREEN_LOCKED;
                        note.to_string()
                    } else {
                        format!("{reason}\n\n{note}")
                    }
                }
                None => reason,
            };
            let mut error = WorkflowError::new(code, "dispatching", reason);
            // The connector never runs in a page it is not injected into.
            error.retryable_before_dispatch = code != "origin_not_injected";
            ExecutionOutcome::not_dispatched(error)
        }
        // The script settled, so this is definite; the page reports what it may
        // have changed before it failed.
        BridgeError::ExecutionFailed { error, effect, .. } => {
            let code = if error.starts_with("response_too_large:") {
                "response_too_large"
            } else {
                "execution_failed"
            };
            ExecutionOutcome::failed(WorkflowError::new(code, "executing", error), effect)
        }
        BridgeError::DispatchedOutcomeUnknown { reason, .. } => {
            ExecutionOutcome::unknown(WorkflowError::new(
                "outcome_unknown",
                "dispatching",
                connector_client::with_lock_note(reason),
            ))
        }
    };
    outcome.dispatch = serde_json::json!({"requestId": request_id, "dispatched": dispatched});
    outcome
}

/// Failure of a connector-built read (snapshot, find, styles): a refusal
/// before dispatch keeps its typed code and `retryableBeforeDispatch:true`
/// (Inter 0.17.6: a hidden-window snapshot said outcome_unknown), and a read
/// that ran or timed out has no effect to quarantine.
fn read_only_error_response(id: &str, what: &str, error: BridgeError) -> Response {
    let mut outcome = bridge_error_outcome(error);
    outcome.effect = connector_client::outcome::EffectStatus::None;
    if let Some(error) = outcome.error.as_mut() {
        error.message = format!("{what} failed: {}", error.message);
    }
    Response::outcome_error(id.to_string(), outcome)
}

/// Machine code for a refusal before dispatch: the first part of the bridge's
/// reason that names one (git-strata: a deadline refusal said
/// `execution_failed`). Callers may have put their own words in front.
pub(crate) fn not_dispatched_code(reason: &str) -> &'static str {
    reason
        .split(':')
        .find_map(|part| {
            Some(match part.trim() {
                "page_navigating" => "page_navigating",
                "page_loading" | "helper_missing" => "page_not_ready",
                "window_not_visible" => "window_not_visible",
                "bridge_not_connected" => "bridge_not_connected",
                "window_not_ready" => "window_not_ready",
                "screen_locked" => "screen_locked",
                "origin_not_injected" => "origin_not_injected",
                "target_changed" => "target_changed",
                "cancelled_before_dispatch" => "cancelled_before_dispatch",
                "execution_timeout" => "execution_timeout",
                _ => return None,
            })
        })
        .unwrap_or("execution_failed")
}

/// `resources` list/release. Releasing is explicit host resolution: the caller
/// asserts it checked the app after an unknown outcome.
pub fn resources(
    id: &str,
    action: Option<&str>,
    request_id: Option<&str>,
    all: bool,
    state: &PluginState,
) -> Response {
    let arbiter = &state.workflow.resources;
    match action.unwrap_or("list") {
        "list" => Response::success(id.to_string(), arbiter.list()),
        "release" => {
            let target = match (request_id, all) {
                (Some(request_id), false) => Some(request_id),
                (None, true) => None,
                _ => {
                    return Response::not_dispatched(
                        id.to_string(),
                        "invalid_arguments",
                        "release needs exactly one of requestId or all=true",
                    );
                }
            };
            let released = arbiter.release(target);
            let mut report = arbiter.list();
            report["released"] = serde_json::json!(released);
            Response::success(id.to_string(), report)
        }
        other => Response::not_dispatched(
            id.to_string(),
            "invalid_arguments",
            format!("Unknown resources action '{other}' (expected list or release)"),
        ),
    }
}

/// A page result with an `error` is a failure: `not_dispatched` when the page
/// says that nothing was dispatched, else `failed` with the effect it reports.
/// Only for the connector's own scripts; a user's script may return anything.
pub(crate) fn page_failure(result: &serde_json::Value) -> Option<ExecutionOutcome> {
    let text = |field: &str| result.get(field).and_then(serde_json::Value::as_str);
    let failure = |default: &str, stage: &str| {
        let code = text("code").unwrap_or(default);
        let mut error = WorkflowError::new(code, stage, text("error")?);
        error.reason = text("reason").map(str::to_owned);
        Some(error)
    };
    let mut outcome = if result.get("dispatched") == Some(&serde_json::Value::Bool(false)) {
        ExecutionOutcome::not_dispatched(failure("target_not_found", "resolving")?)
    } else {
        let effect = match text("effect") {
            Some("none") => EffectStatus::None,
            _ => EffectStatus::Possible,
        };
        ExecutionOutcome::failed(failure("execution_failed", "executing")?, effect)
    };
    outcome.data = result.clone();
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{PluginState, RefEntry};
    use serde_json::json;

    #[test]
    fn read_only_failures_never_quarantine_and_keep_dispatch_facts() {
        connector_client::screen::force_screen_locked(Some(Some(false)));
        use crate::bridge::BridgeError;
        use connector_client::outcome::{EffectStatus, ExecutionStatus};
        // R2 0.17.7: `get url` with no bridge client quarantined backend + UI.
        let mut unknown = super::eval_error_outcome(
            BridgeError::DispatchedOutcomeUnknown {
                request_id: "r".into(),
                reason: "Script execution timeout (eval path)".into(),
            },
            1000,
        );
        assert!(
            crate::protocol::Response::outcome_error("id".into(), unknown.clone())
                .requires_quarantine()
        );
        super::read_only_outcome(&mut unknown);
        assert_eq!(unknown.effect, EffectStatus::None);
        assert_eq!(unknown.execution, ExecutionStatus::Failed);
        assert!(
            !crate::protocol::Response::outcome_error("id".into(), unknown).requires_quarantine()
        );

        // Inter 0.17.6: a hidden-window snapshot said outcome_unknown and
        // retryableBeforeDispatch:false; it must match eval.
        let response = super::read_only_error_response(
            "id",
            "DOM snapshot",
            BridgeError::NotDispatched {
                request_id: "r".into(),
                reason: "window_not_visible: the page did not answer a liveness probe".into(),
            },
        );
        assert!(!response.requires_quarantine());
        let outcome = response.outcome.clone().unwrap();
        assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
        assert_eq!(outcome.dispatch["dispatched"], serde_json::json!(false));
        let error = outcome.error.unwrap();
        assert_eq!(error.code, "window_not_visible");
        assert!(error.retryable_before_dispatch);
        assert!(
            error
                .message
                .starts_with("DOM snapshot failed: window_not_visible")
        );
    }

    #[test]
    fn a_locked_screen_is_named_instead_of_a_dead_page() {
        use crate::bridge::BridgeError;
        use connector_client::screen::force_screen_locked;
        let refused = || BridgeError::NotDispatched {
            request_id: "req-lock".into(),
            reason: "window_not_visible: window 'main' is hidden. Rerun with --bring-to-front"
                .into(),
        };
        force_screen_locked(Some(Some(true)));
        let outcome = super::bridge_error_outcome(refused());
        let error = outcome.error.as_ref().unwrap();
        assert_eq!(error.code, "screen_locked");
        assert!(error.retryable_before_dispatch);
        assert!(error.message.contains("app is alive"));
        assert!(
            error.message.starts_with("screen_locked:"),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("--bring-to-front"),
            "{}",
            error.message
        );
        let unknown = super::bridge_error_outcome(BridgeError::DispatchedOutcomeUnknown {
            request_id: "req-lock".into(),
            reason: "page did not answer".into(),
        });
        let error = unknown.error.as_ref().unwrap();
        assert_eq!(error.code, "outcome_unknown");
        assert!(error.message.contains("screen_locked"));
        force_screen_locked(Some(Some(false)));
        let outcome = super::bridge_error_outcome(refused());
        assert_eq!(outcome.error.as_ref().unwrap().code, "window_not_visible");
        force_screen_locked(None);
    }

    #[test]
    fn modern_ref_resolver_never_falls_back_to_css_or_fuzzy_name() {
        let entry: RefEntry = serde_json::from_value(serde_json::json!({
            "tag":"button", "role":"button", "name":"Save", "selector":"#save",
            "identity":"opaque-ref"
        }))
        .unwrap();
        let script = ref_resolver_block("target", "e1", &entry);
        assert!(script.contains(r#"resolveRef("opaque-ref")"#));
        assert!(!script.contains("querySelector"));
        assert!(!script.contains("includes"));
        let serialized = serde_json::to_value(&entry).unwrap();
        assert_eq!(serialized["identity"], "opaque-ref");
        // A frontend that pushes its own snapshot may know no identities.
        let legacy: RefEntry = serde_json::from_value(serde_json::json!({
            "tag":"button", "role":null, "name":"Save", "selector":"#save", "nth":null
        }))
        .unwrap();
        assert!(legacy.identity.is_none());
        let script = ref_resolver_block("target", "e1", &legacy);
        assert!(script.contains(r##"const __selector = "#save";"##));
    }

    #[test]
    fn transport_error_mapping_preserves_dispatch_certainty() {
        use crate::bridge::BridgeError;
        use connector_client::outcome::{EffectStatus, ExecutionStatus};
        let before = super::bridge_error_outcome(BridgeError::NotDispatched {
            request_id: "r1".into(),
            reason: "missing window".into(),
        });
        assert_eq!(before.execution, ExecutionStatus::NotDispatched);
        assert_eq!(before.effect, EffectStatus::None);
        let unknown = super::bridge_error_outcome(BridgeError::DispatchedOutcomeUnknown {
            request_id: "r2".into(),
            reason: "disconnected".into(),
        });
        assert_eq!(unknown.execution, ExecutionStatus::OutcomeUnknown);
        assert_eq!(unknown.dispatch["requestId"], "r2");
        let failed = super::bridge_error_outcome(BridgeError::ExecutionFailed {
            request_id: "r3".into(),
            error: "threw after writing".into(),
            effect: EffectStatus::Possible,
        });
        assert_eq!(failed.execution, ExecutionStatus::Failed);
        assert_eq!(failed.effect, EffectStatus::Possible);
        assert_eq!(failed.error.unwrap().code, "execution_failed");
        let too_large = super::bridge_error_outcome(BridgeError::ExecutionFailed {
            request_id: "r4".into(),
            error: "response_too_large: the result is 70 MiB".into(),
            effect: EffectStatus::None,
        });
        assert_eq!(too_large.execution, ExecutionStatus::Failed);
        assert_eq!(too_large.error.unwrap().code, "response_too_large");
    }

    #[test]
    fn a_page_result_with_an_error_is_a_failure() {
        use connector_client::outcome::ExecutionStatus::{Failed, NotDispatched};
        for (result, execution, effect, code) in [
            (
                json!({"error":"covered","code":"not_actionable","reason":"covered","dispatched":false}),
                NotDispatched,
                EffectStatus::None,
                "not_actionable",
            ),
            (
                json!({"error":"no such element","dispatched":false}),
                NotDispatched,
                EffectStatus::None,
                "target_not_found",
            ),
            (
                json!({"error":"not checked","code":"postcondition_failed","dispatched":true,"effect":"none"}),
                Failed,
                EffectStatus::None,
                "postcondition_failed",
            ),
            (
                json!({"error":"threw"}),
                Failed,
                EffectStatus::Possible,
                "execution_failed",
            ),
        ] {
            let outcome = page_failure(&result).unwrap();
            assert_eq!(
                (outcome.execution, outcome.effect),
                (execution, effect),
                "{result}"
            );
            assert_eq!(outcome.data, result);
            let error = outcome.error.unwrap();
            assert_eq!(error.code, code, "{result}");
            assert_eq!(error.message, result["error"]);
            assert_eq!(error.reason.as_deref(), result["reason"].as_str());
        }
        for fine in [
            json!({"found":true}),
            json!({"dispatched":false}),
            json!({"error":null}),
            json!("error"),
        ] {
            assert_eq!(page_failure(&fine), None, "{fine}");
        }
    }

    #[test]
    fn deadline_refusals_name_the_page_state_and_are_retryable() {
        connector_client::screen::force_screen_locked(Some(Some(false)));
        // git-strata: the refusal said execution_failed / retryable false.
        use crate::bridge::BridgeError;
        for (reason, code) in [
            (
                "page_navigating: the page was navigating away until the deadline; the script did not run",
                "page_navigating",
            ),
            (
                "page_loading: the page was still loading until the deadline; the script did not run",
                "page_not_ready",
            ),
            (
                "helper_missing: the page was missing the connector bridge until the deadline",
                "page_not_ready",
            ),
            (
                "window_not_visible: the page did not answer",
                "window_not_visible",
            ),
            (
                "bridge_not_connected: the page was not connected to the connector bridge until the deadline",
                "bridge_not_connected",
            ),
            (
                "Snapshot failed: window_not_visible: the page did not answer",
                "window_not_visible",
            ),
            (
                "origin_not_injected: the plugin does not run on https://example.com",
                "origin_not_injected",
            ),
            (
                "cancelled_before_dispatch: the client is gone; the script did not run",
                "cancelled_before_dispatch",
            ),
            (
                "execution_timeout: the page was too busy until the deadline; the script did not run",
                "execution_timeout",
            ),
            (
                "Bridge client for window 'main' is not connected",
                "execution_failed",
            ),
        ] {
            let outcome = super::bridge_error_outcome(BridgeError::NotDispatched {
                request_id: "r".into(),
                reason: reason.into(),
            });
            let error = outcome.error.unwrap();
            assert_eq!(error.code, code, "{reason}");
            // Waiting does not bring the connector into a page it skips.
            let retryable = code != "origin_not_injected";
            assert_eq!(error.retryable_before_dispatch, retryable, "{reason}");
        }
    }

    #[tokio::test]
    async fn legacy_boundaries_preserve_failure_and_dispatch_counts() {
        use crate::protocol::ResponsePayload;
        use connector_client::outcome::{ExecutionStatus, VerificationStatus};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let dir = std::env::temp_dir().join(format!(
            "connector-handler-boundary-{}",
            uuid::Uuid::new_v4()
        ));
        let state = PluginState::new(dir.clone()).unwrap();
        let bridge = crate::bridge::Bridge::start().unwrap();
        let address = format!("ws://127.0.0.1:{}", bridge.port());
        let mut socket = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok((socket, _)) = tokio_tungstenite::connect_async(&address).await {
                    break socket;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        socket
            .send(Message::Text(
                json!({"type":"hello","windowId":"main","bridgeKey":crate::identity::bridge_key("main")}).to_string().into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while bridge.status().await["clients"]
                .as_array()
                .unwrap()
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let worker = tokio::spawn(async move {
            let mut replies = [
                json!({"action":"click","tag":"button"}),
                json!({"error":"user saved text","ok":false}),
                json!({"windowId":"wrong","applied":true,"pageEpoch":"page"}),
                json!({"windowId":"main","applied":true,"pageEpoch":"page"}),
            ]
            .into_iter();
            let mut writes = 0;
            while replies.len() > 0 {
                let message = socket.next().await.unwrap().unwrap();
                let command: serde_json::Value =
                    serde_json::from_str(message.to_text().unwrap()).unwrap();
                let script = command["script"].as_str().unwrap();
                if script.contains("action: \"click\"") {
                    writes += 1;
                }
                let result = if script.contains("connectorWait") {
                    json!({"found":false,"timeout":true,"elapsed_ms":5})
                } else {
                    replies.next().unwrap()
                };
                socket
                    .send(Message::Text(
                        json!({"id":command["id"],"result":result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            writes
        });

        let wait = super::wait_for(
            "wait",
            Some("#missing"),
            "css",
            None,
            None,
            None,
            None,
            None,
            5,
            "main",
            &bridge,
            &state,
        )
        .await;
        assert!(matches!(wait.payload, ResponsePayload::Error { .. }));
        assert_eq!(
            wait.outcome.unwrap().error.unwrap().code,
            "condition_timeout"
        );
        let act = super::webview_act_and_verify(
            "act",
            "click",
            Some("#save"),
            None,
            None,
            None,
            Some("#receipt"),
            None,
            5,
            false,
            false,
            false,
            false,
            false,
            "main",
            &bridge,
            None,
            &state,
        )
        .await;
        assert!(matches!(act.payload, ResponsePayload::Error { .. }));
        let outcome = act.outcome.unwrap();
        assert_eq!(outcome.execution, ExecutionStatus::Completed);
        assert_eq!(outcome.verification, VerificationStatus::Failed);
        assert_eq!(outcome.error.unwrap().code, "postcondition_failed");
        assert_eq!(outcome.data["actionResult"]["action"], "click");
        assert_eq!(
            outcome.data["waitOutcome"]["error"]["code"],
            "condition_timeout"
        );
        let query =
            super::execute_js("query", "readStoredValue()", "main", None, false, &bridge).await;
        assert!(
            matches!(query.payload, ResponsePayload::Success { .. }),
            "business error fields are not tool errors"
        );
        let rejected = super::ipc_monitor("monitor", "start", "main", &state, &bridge).await;
        assert!(matches!(rejected.payload, ResponsePayload::Error { .. }));
        assert!(rejected.outcome.unwrap().data["applied"].is_null());
        let accepted = super::ipc_monitor("monitor", "start", "main", &state, &bridge).await;
        let ResponsePayload::Success { result } = accepted.payload else {
            panic!("the page applied the monitor");
        };
        assert_eq!(result["applied"], true);
        let missing =
            super::ipc_monitor("missing-monitor", "start", "missing", &state, &bridge).await;
        assert!(matches!(missing.payload, ResponsePayload::Error { .. }));
        assert_eq!(
            missing.outcome.unwrap().execution,
            ExecutionStatus::NotDispatched
        );
        let monitors = state.capture.monitor_reports();
        assert_eq!(monitors.len(), 1, "an unsent start changes nothing");
        assert_eq!(monitors[0]["windowId"], "main");
        assert_eq!(monitors[0]["applied"], true);
        assert_eq!(
            worker.await.unwrap(),
            1,
            "one action dispatch; no retry after failed verification"
        );
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preflight_rejects_unknown_drag_strategy_before_dispatch() {
        for (args, refused) in [
            (json!({"action":"drag","drag_strategy":"html5"}), true),
            (json!({"action":"drag","drag_strategy":"pointer"}), false),
            (json!({"action":"drag","drag_strategy":null}), false),
            (json!({"action":"click","drag_strategy":"bogus"}), false),
        ] {
            let error = preflight_error("webview_interact", &args);
            assert_eq!(error.is_some(), refused, "{args}: {error:?}");
        }
    }
}
