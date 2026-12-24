//! Why a capture failed, and whether another attempt can help.

use crate::bridge::BridgeError;
use crate::handlers::not_dispatched_code;
use connector_client::outcome::{EffectStatus, ExecutionOutcome, WorkflowError};
use serde_json::{Value, json};

/// A capture changes nothing, so repeating one is always safe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Retry {
    No,
    /// The page changed under the capture: try again, but not for ever.
    Changed,
    /// The page is loading: that ends, so wait for it.
    Loading,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CaptureError {
    pub code: String,
    pub message: String,
    /// What makes an element `not_actionable`.
    pub reason: Option<String>,
    pub retry: Retry,
    /// Set once the capture has been repeated in vain.
    pub attempts: Option<u32>,
}

fn retry_for(code: &str) -> Retry {
    match code {
        "capture_context_changed" | "runtime_unavailable" => Retry::Changed,
        "page_navigating"
        | "page_not_ready"
        | "capture_not_ready"
        | "bridge_not_connected"
        | "window_not_ready" => Retry::Loading,
        _ => Retry::No,
    }
}

impl CaptureError {
    pub(super) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        Self {
            retry: retry_for(&code),
            code,
            message: message.into(),
            reason: None,
            attempts: None,
        }
    }

    /// The caller asked for something that cannot be captured.
    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message)
    }

    pub(super) fn or_retry(self, retry: Retry) -> Self {
        Self { retry, ..self }
    }

    /// An error the page reports in its answer.
    pub(super) fn from_page(error: &Value) -> Self {
        let text = |field: &str| error[field].as_str();
        let message = text("message").unwrap_or("the page gave no reason");
        match text("code").unwrap_or("capture_failed") {
            // The document or its runtime was replaced; the next attempt asks
            // the new one.
            "stale_context" | "runtime_missing" => Self::new(
                "capture_context_changed",
                format!("the page was replaced ({message})"),
            ),
            "deadline_expired" => Self::new("capture_timeout", message),
            code => Self {
                reason: text("reason").map(str::to_owned),
                ..Self::new(code, message)
            },
        }
    }

    /// Whether the request itself is the problem, so that every other way to
    /// take the picture would fail as well.
    pub(super) fn refuses_request(&self) -> bool {
        matches!(
            self.code.as_str(),
            "invalid_arguments"
                | "window_not_found"
                | "ref_not_cached"
                | "stale_ref"
                | "target_not_found"
                | "ambiguous_target"
                | "not_actionable"
                | "unsupported_feature"
        )
    }

    /// The error object of an inspection operation.
    pub(super) fn to_value(&self) -> Value {
        let mut value = json!({
            "code": self.code,
            "message": self.text(),
            "stage": "screenshot",
        });
        if let Some(reason) = &self.reason {
            value["reason"] = json!(reason);
        }
        if let Some(attempts) = self.attempts {
            value["attempts"] = json!(attempts);
            value["retryableBeforeDispatch"] = json!(true);
        }
        value
    }

    pub(super) fn into_outcome(self) -> ExecutionOutcome {
        let refused = self.refuses_request() || self.attempts.is_some();
        let mut error = WorkflowError::new(&self.code, "screenshot", self.text());
        error.reason = self.reason;
        error.retryable_before_dispatch = self.attempts.is_some();
        let mut outcome = if refused {
            ExecutionOutcome::not_dispatched(error)
        } else {
            ExecutionOutcome::failed(error, EffectStatus::None)
        };
        if let Some(attempts) = self.attempts {
            outcome.data = json!({"attempts": attempts});
        }
        outcome
    }

    fn text(&self) -> &str {
        if self.message.is_empty() {
            &self.code
        } else {
            &self.message
        }
    }
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            f.write_str(&self.code)
        } else {
            write!(f, "{}: {}", self.code, self.message)
        }
    }
}

/// Native backends and the pixel code report `code: message`.
impl From<&str> for CaptureError {
    fn from(text: &str) -> Self {
        let is_code = |head: &str| {
            head.contains('_') && head.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        };
        match text.split_once(": ").unwrap_or((text, "")) {
            (code, message) if is_code(code) => Self::new(code, message),
            _ => Self::new("capture_failed", text),
        }
    }
}

impl From<String> for CaptureError {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl From<BridgeError> for CaptureError {
    fn from(error: BridgeError) -> Self {
        match error {
            BridgeError::NotDispatched { reason, .. } => match not_dispatched_code(&reason) {
                "target_changed" => Self::new("capture_context_changed", reason),
                // The runtime could not be asked or installed.
                "execution_failed" | "execution_timeout" => {
                    Self::new("runtime_unavailable", reason)
                }
                code => {
                    let message = reason
                        .split_once(&format!("{code}: "))
                        .map_or(reason.as_str(), |(_, message)| message);
                    Self::new(code, message)
                }
            },
            BridgeError::ExecutionFailed { error, .. } => error.into(),
            // A reload closed the channel under the question.
            BridgeError::DispatchedOutcomeUnknown { reason, .. } => Self::new(
                "capture_context_changed",
                format!("the page did not answer: {reason}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(reason: &str) -> CaptureError {
        BridgeError::NotDispatched {
            request_id: "r".into(),
            reason: reason.into(),
        }
        .into()
    }

    #[test]
    fn refusals_name_their_code_and_say_whether_waiting_helps() {
        for (reason, code, retry) in [
            (
                "page_navigating: Target document is navigating",
                "page_navigating",
                Retry::Loading,
            ),
            (
                "Runtime context probe failed: not_dispatched: window_not_visible: hidden (requestId: r)",
                "window_not_visible",
                Retry::No,
            ),
            (
                "origin_not_injected: Current origin is outside host configuration",
                "origin_not_injected",
                Retry::No,
            ),
            (
                "target_changed: The window shows another document now",
                "capture_context_changed",
                Retry::Changed,
            ),
            (
                "Trusted bootstrap or allowed origin unavailable",
                "runtime_unavailable",
                Retry::Changed,
            ),
            (
                "execution_timeout: the page was too busy until the deadline; the script did not run",
                "runtime_unavailable",
                Retry::Changed,
            ),
        ] {
            let error = refused(reason);
            assert_eq!(
                (error.code.as_str(), error.retry),
                (code, retry),
                "{reason}"
            );
        }
        assert_eq!(
            refused("page_navigating: Target document is navigating").message,
            "Target document is navigating"
        );
    }

    #[test]
    fn a_reload_under_a_capture_is_never_an_unknown_outcome() {
        // Inter: a screenshot during reload said outcome_unknown.
        let closed: CaptureError = BridgeError::DispatchedOutcomeUnknown {
            request_id: "r".into(),
            reason: "Bridge response channel closed".into(),
        }
        .into();
        assert_eq!(closed.code, "capture_context_changed");
        assert_eq!(closed.retry, Retry::Changed);
    }

    #[test]
    fn native_and_page_errors_keep_their_own_code() {
        let native = CaptureError::from("geometry_unknown: invalid rectangle");
        assert_eq!(
            (native.code.as_str(), native.message.as_str()),
            ("geometry_unknown", "invalid rectangle")
        );
        let bare = CaptureError::from("capture_budget_exceeded");
        assert_eq!(bare.to_value()["message"], "capture_budget_exceeded");
        let prose = CaptureError::from("Script timed out: no answer");
        assert_eq!(
            prose.to_string(),
            "capture_failed: Script timed out: no answer"
        );

        let page = CaptureError::from_page(
            &json!({"code":"not_actionable","message":"hidden","reason":"not_visible"}),
        );
        assert_eq!(page.to_value()["reason"], "not_visible");
        let gone = CaptureError::from_page(&json!({"code":"stale_context","message":"x"}));
        assert_eq!(gone.retry, Retry::Changed);
    }

    #[test]
    fn a_bad_request_is_told_apart_from_a_failed_capture() {
        let outcome = |error: CaptureError| serde_json::to_value(error.into_outcome()).unwrap();
        let gone = outcome(CaptureError::new("stale_ref", "gone"));
        assert_eq!(gone["execution"], "not_dispatched", "{gone}");
        let failed = outcome(CaptureError::new("capture_failed", "xcap"));
        assert_eq!(
            (failed["execution"].as_str(), failed["effect"].as_str()),
            (Some("failed"), Some("none")),
            "{failed}"
        );
        let repeated = outcome(CaptureError {
            attempts: Some(3),
            ..CaptureError::new("capture_context_changed", "moved")
        });
        assert_eq!(repeated["data"]["attempts"], 3, "{repeated}");
        assert_eq!(repeated["error"]["retryableBeforeDispatch"], true);
    }
}
