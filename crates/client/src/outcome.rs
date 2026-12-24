//! Execution facts, verification, and effects are independent from business JSON.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    NotDispatched,
    Completed,
    Failed,
    OutcomeUnknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    NotRequested,
    Passed,
    Failed,
    Inconclusive,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    None,
    Possible,
    Confirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowError {
    pub code: String,
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub retryable_before_dispatch: bool,
    /// Why a target is `not_actionable`, such as `covered`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
impl WorkflowError {
    pub fn new(
        code: impl Into<String>,
        stage: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            stage: stage.into(),
            message: message.into(),
            retryable_before_dispatch: false,
            reason: None,
        }
    }
}
impl std::fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for WorkflowError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionOutcome {
    pub execution: ExecutionStatus,
    pub verification: VerificationStatus,
    pub effect: EffectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WorkflowError>,
    #[serde(default)]
    pub timing: Value,
    #[serde(default)]
    pub dispatch: Value,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub coverage: Value,
    #[serde(default)]
    pub warnings: Vec<String>,
}
impl ExecutionOutcome {
    pub fn completed(data: Value, effect: EffectStatus) -> Self {
        Self {
            execution: ExecutionStatus::Completed,
            verification: VerificationStatus::NotRequested,
            effect,
            effect_scope: None,
            data,
            error: None,
            timing: json!({}),
            dispatch: json!({}),
            evidence_refs: Vec::new(),
            coverage: json!({"businessPersistence":"unobserved"}),
            warnings: Vec::new(),
        }
    }
    pub fn not_dispatched(error: WorkflowError) -> Self {
        Self {
            execution: ExecutionStatus::NotDispatched,
            error: Some(error),
            ..Self::completed(Value::Null, EffectStatus::None)
        }
    }
    pub fn failed(error: WorkflowError, effect: EffectStatus) -> Self {
        Self {
            execution: ExecutionStatus::Failed,
            error: Some(error),
            ..Self::completed(Value::Null, effect)
        }
    }
    pub fn unknown(error: WorkflowError) -> Self {
        Self {
            execution: ExecutionStatus::OutcomeUnknown,
            error: Some(error),
            ..Self::completed(Value::Null, EffectStatus::Possible)
        }
    }
    /// Required verification must pass; business data never decides tool success.
    pub fn is_success(&self, expect: bool) -> bool {
        self.execution == ExecutionStatus::Completed
            && self.error.is_none()
            && if expect {
                self.verification == VerificationStatus::Passed
            } else {
                matches!(
                    self.verification,
                    VerificationStatus::NotRequested | VerificationStatus::Passed
                )
            }
    }
}

/// Tools that only look at the page, without their `webview_` prefix.
const READS: &[&str] = &[
    "screenshot",
    "dom_snapshot",
    "find_element",
    "get_styles",
    "wait_for",
    "wait",
];

/// Outcome of a failure whose handler gave no typed outcome. The handler has
/// returned, so the failure is definite, and one that may have written
/// something says so itself. Only the reported code tells otherwise.
pub fn legacy_error_outcome(tool: &str, error: WorkflowError) -> ExecutionOutcome {
    let canonical = tool.strip_prefix("webview_").unwrap_or(tool);
    if canonical == "screenshot" && error.message.contains("snapdom not available") {
        // The DOM renderer is missing: name the capture that works without it.
        let message = format!(
            "{}\n\nhint: the legacy screenshot fallback needs window.snapdom; pass --source webview_native (or window_native) to use the native capture instead",
            error.message
        );
        return ExecutionOutcome::failed(
            WorkflowError::new("capability_unavailable", "executing", message),
            EffectStatus::None,
        );
    }
    if error.code == "outcome_unknown" {
        let mut out = ExecutionOutcome::unknown(error);
        // Plugins up to 0.17.12 report every error without a type like this,
        // and lock the app for a minute unless it says `none`.
        if READS.contains(&canonical) {
            out.effect = EffectStatus::None;
        }
        out
    } else if error.retryable_before_dispatch
        || crate::error::NOTHING_RAN.contains(&error.code.as_str())
    {
        ExecutionOutcome::not_dispatched(error)
    } else {
        ExecutionOutcome::failed(error, EffectStatus::None)
    }
}

/// Adapter for known legacy tool contracts. It deliberately does not inspect
/// arbitrary query results for business `error`, `ok`, or `found` fields.
pub fn legacy_outcome(tool: &str, value: Value) -> ExecutionOutcome {
    let canonical = tool.strip_prefix("webview_").unwrap_or(tool);
    let mut out = ExecutionOutcome::completed(value, EffectStatus::Possible);
    if matches!(canonical, "wait_for" | "wait") {
        out.effect = EffectStatus::None;
        if out.data.get("timeout").and_then(Value::as_bool) == Some(true)
            && out.data.get("found").and_then(Value::as_bool) == Some(false)
        {
            out.execution = ExecutionStatus::Failed;
            out.error = Some(WorkflowError::new(
                "condition_timeout",
                "waiting",
                "Wait condition timed out",
            ));
        }
    }
    if canonical == "act_and_verify" {
        match out.data.get("verdict").and_then(Value::as_str) {
            Some("failed") => {
                out.verification = VerificationStatus::Failed;
                out.error = Some(WorkflowError::new(
                    "postcondition_failed",
                    "verifying",
                    "Action verification failed",
                ));
            }
            Some("passed") => out.verification = VerificationStatus::Passed,
            Some("inconclusive") => out.verification = VerificationStatus::Inconclusive,
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_returned_error_is_a_definite_failure_without_effect_for_every_tool() {
        for tool in [
            "dom_snapshot",
            "screenshot",
            "wait_for",
            "interact",
            "webview_keyboard",
            "ipc_execute_command",
            "execute_js",
        ] {
            let out = legacy_error_outcome(
                tool,
                WorkflowError::new("execution_failed", "executing", "failed"),
            );
            assert_eq!(out.execution, ExecutionStatus::Failed, "{tool}");
            assert_eq!(out.effect, EffectStatus::None, "{tool}");
        }
        let unknown = legacy_error_outcome(
            "ipc_capture",
            WorkflowError::new("outcome_unknown", "dispatching", "page went away"),
        );
        assert_eq!(unknown.execution, ExecutionStatus::OutcomeUnknown);
        assert_eq!(unknown.effect, EffectStatus::Possible);
        let mut busy = WorkflowError::new("capture_context_changed", "capturing", "reloaded");
        busy.retryable_before_dispatch = true;
        let invalid = WorkflowError::new("invalid_arguments", "preparing", "waitMs");
        for refused in [busy, invalid] {
            assert_eq!(
                legacy_error_outcome("screenshot", refused).execution,
                ExecutionStatus::NotDispatched
            );
        }
    }

    #[test]
    fn a_read_that_a_released_plugin_reports_as_unknown_had_no_effect() {
        for (tool, effect) in [
            ("webview_screenshot", EffectStatus::None),
            ("webview_dom_snapshot", EffectStatus::None),
            ("webview_find_element", EffectStatus::None),
            ("webview_get_styles", EffectStatus::None),
            ("webview_wait_for", EffectStatus::None),
            ("wait", EffectStatus::None),
            ("webview_interact", EffectStatus::Possible),
            ("webview_execute_js", EffectStatus::Possible),
            ("ipc_execute_command", EffectStatus::Possible),
        ] {
            let error = WorkflowError::new("outcome_unknown", "dispatching", "Unknown mode");
            let out = legacy_error_outcome(tool, error);
            assert_eq!(out.execution, ExecutionStatus::OutcomeUnknown, "{tool}");
            assert_eq!(out.effect, effect, "{tool}");
        }
    }

    #[test]
    fn errors_from_a_newer_plugin_still_parse() {
        let error: WorkflowError = serde_json::from_value(json!({
            "code":"not_actionable","stage":"resolving","message":"covered","reason":"covered",
            "addedLater":true
        }))
        .unwrap();
        assert_eq!(error.reason.as_deref(), Some("covered"));
    }

    #[test]
    fn a_missing_dom_renderer_is_a_definite_effect_free_screenshot_failure() {
        let error = WorkflowError::new(
            "execution_failed",
            "executing",
            "Screenshot failed: execution_failed: snapdom not available — install @zumer/snapdom",
        );
        let out = legacy_error_outcome("screenshot", error);
        assert_eq!(out.execution, ExecutionStatus::Failed);
        assert_eq!(out.effect, EffectStatus::None);
        let error = out.error.unwrap();
        assert_eq!(error.code, "capability_unavailable");
        assert!(error.message.contains("--source webview_native"));
    }

    #[test]
    fn business_json_does_not_decide_success() {
        for data in [
            json!({"error":"saved text"}),
            json!({"found":false,"timeout":true}),
            json!({"verdict":"failed"}),
            json!({"ok":false}),
        ] {
            assert!(legacy_outcome("query", data).is_success(false));
        }
    }
    #[test]
    fn known_wait_and_verification_failures_propagate() {
        assert!(
            !legacy_outcome("webview_wait_for", json!({"found":false,"timeout":true}))
                .is_success(false)
        );
        let outcome = legacy_outcome("webview_act_and_verify", json!({"verdict":"failed"}));
        assert_eq!(outcome.execution, ExecutionStatus::Completed);
        assert_eq!(outcome.verification, VerificationStatus::Failed);
        assert!(!outcome.is_success(false));
    }
    #[test]
    fn undispatched_verified_state_is_not_success() {
        let mut out = ExecutionOutcome::not_dispatched(WorkflowError::new(
            "not_actionable",
            "preparing",
            "disabled",
        ));
        out.verification = VerificationStatus::Passed;
        assert!(!out.is_success(true));
    }
    #[test]
    fn the_unknown_status_keeps_its_name() {
        assert_eq!(
            serde_json::to_value(ExecutionStatus::OutcomeUnknown).unwrap(),
            json!("outcome_unknown")
        );
    }
}
