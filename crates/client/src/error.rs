//! Typed client errors.
//!
//! A [`ConnectorError`] prints the text the string-based calls have always
//! returned. Decide on [`ConnectorError::code`] and
//! [`ConnectorError::outcome`], never on that text.

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::outcome::{EffectStatus, ExecutionOutcome, ExecutionStatus, WorkflowError};

/// Codes that mean the command never started, for an error that came without
/// an outcome.
pub(crate) const NOTHING_RAN: &[&str] = &[
    "ambiguous_app",
    "ambiguous_target",
    "app_identity_mismatch",
    "app_not_found",
    "bridge_not_connected",
    "capability_unavailable",
    "connection_failed",
    "identity_unavailable",
    "invalid_arguments",
    "invalid_spec",
    "not_actionable",
    "not_connected",
    "origin_not_injected",
    "page_navigating",
    "page_not_ready",
    "project_mismatch",
    "protocol_mismatch",
    "ref_not_cached",
    "resource_busy",
    "screen_locked",
    "stale_pid_file",
    "stale_ref",
    "target_not_found",
    "unauthorized",
    "unavailable",
    "unsupported_feature",
    "window_not_ready",
    "window_not_visible",
];

/// A failed call: its text, its stable code and what is known about execution.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectorError {
    text: String,
    /// `stage` is empty when the error does not name one.
    detail: Box<WorkflowError>,
    outcome: Option<Box<ExecutionOutcome>>,
    silence: bool,
}

impl ConnectorError {
    /// `text`, for an error that [`Self::is_silence`].
    pub(crate) fn silence(text: &str) -> Self {
        Self {
            silence: true,
            ..Self::parse(text)
        }
    }

    /// Whether something took the connection and then said nothing until the
    /// time was over, like an app that is busy or paused in a debugger. The
    /// port of an app that is gone refuses the connection.
    pub fn is_silence(&self) -> bool {
        self.silence
    }

    /// Stable machine code; `execution_failed` when the error names none.
    pub fn code(&self) -> &str {
        &self.detail.code
    }

    /// Whether the command ran, and with what effect. `None` when the error
    /// does not say, as in a bare text from an older plugin.
    pub fn outcome(&self) -> Option<&ExecutionOutcome> {
        self.outcome.as_deref()
    }

    /// The outcome, or for an error that does not say: a definite failure
    /// that may have changed something.
    pub fn into_outcome(self) -> ExecutionOutcome {
        match self.outcome {
            Some(outcome) => *outcome,
            None => ExecutionOutcome::failed(
                with_stage(&self.detail, ExecutionStatus::Failed),
                EffectStatus::Possible,
            ),
        }
    }

    /// Read an error text back, whichever shape it has: the
    /// `{"error", "outcome"}` envelope, the JSON report of an inspection or
    /// workflow command, a page script's `{"error", "dispatched"}` result,
    /// `code: message`, or any of these behind `Error: ` or `… failed: `.
    pub fn parse(text: &str) -> Self {
        let (mut detail, mut outcome) = read_text(text);
        if detail.code == "execution_failed" {
            // The execution state names the code when nothing else does.
            match outcome.as_ref().map(|outcome| outcome.execution) {
                Some(ExecutionStatus::OutcomeUnknown) => detail.code = "outcome_unknown".into(),
                Some(ExecutionStatus::NotDispatched) => detail.code = "not_dispatched".into(),
                _ => {}
            }
        }
        if let Some(code) = precise_code(&detail) {
            detail.code = code.into();
            outcome = None;
        }
        let outcome = outcome
            .or_else(|| presumed_outcome(&detail))
            .map(|mut outcome| {
                outcome.error = Some(with_stage(&detail, outcome.execution));
                Box::new(outcome)
            });
        Self {
            text: text.to_owned(),
            detail: Box::new(detail),
            outcome,
            silence: false,
        }
    }

    /// An error reply from the plugin.
    pub(crate) fn from_reply(error: &Value, outcome: Option<&Value>) -> Self {
        match outcome {
            Some(outcome) => Self::parse(&json!({"error": error, "outcome": outcome}).to_string()),
            None => Self::parse(error.as_str().unwrap_or("Unknown error")),
        }
    }
}

impl std::fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for ConnectorError {}

impl From<ConnectorError> for String {
    fn from(error: ConnectorError) -> Self {
        error.text
    }
}

/// What an error text says, and the outcome it carries, if any.
type Reading = (WorkflowError, Option<ExecutionOutcome>);

fn read_text(text: &str) -> Reading {
    let body = text.trim_start_matches("Error: ");
    let mut rest = body;
    loop {
        if let Ok(report) = serde_json::from_str::<Map<String, Value>>(rest) {
            return read_report(&report, rest);
        }
        let (head, tail) = rest.split_once(": ").unwrap_or((rest, ""));
        let (code, message) = match head {
            // Texts without a code: this client's own, and the plugin's
            // refusal of a request it cannot parse.
            "Not connected" => ("not_connected", rest),
            "WebSocket connection failed" => ("connection_failed", rest),
            "Command must be a JSON object" => ("invalid_arguments", rest),
            "Invalid request" if tail.starts_with("unknown variant") => {
                ("capability_unavailable", rest)
            }
            "Invalid request" => ("invalid_arguments", rest),
            "not_dispatched" => {
                // The reason may start with its own, more precise code.
                let (code, message) = match tail.split_once(": ") {
                    Some((code, message)) if is_code(code) => (code, message),
                    _ => (head, tail),
                };
                let detail = WorkflowError::new(code, "", message);
                let outcome = ExecutionOutcome::not_dispatched(detail.clone());
                return (detail, Some(outcome));
            }
            _ if tail.is_empty() => ("execution_failed", body),
            _ if is_code(head) => (head, tail),
            // Prose in front of the reason: `Screenshot failed: `.
            _ if head.ends_with("failed") => {
                rest = tail;
                continue;
            }
            _ => ("execution_failed", body),
        };
        return (WorkflowError::new(code, "", message), None);
    }
}

fn read_report(report: &Map<String, Value>, body: &str) -> Reading {
    let outcome = report
        .get("outcome")
        .and_then(|outcome| ExecutionOutcome::deserialize(outcome).ok());
    let text = |key: &str| report.get(key).and_then(Value::as_str);
    if let Some(code) = text("code") {
        let mut detail = WorkflowError::new(
            code,
            text("stage").unwrap_or_default(),
            text("message").or(text("error")).unwrap_or(code),
        );
        detail.retryable_before_dispatch =
            report.get("retryableBeforeDispatch") == Some(&Value::Bool(true));
        detail.reason = text("reason").map(str::to_owned);
        let outcome = outcome.or_else(|| page_outcome(report, &detail));
        return (detail, outcome);
    }
    let (inner, nested) = match report.get("error") {
        Some(Value::Object(inner)) => read_report(inner, body),
        Some(Value::String(inner)) => read_text(inner),
        _ => (WorkflowError::new("execution_failed", "", body), None),
    };
    let Some(outcome) = outcome else {
        let outcome = nested.or_else(|| page_outcome(report, &inner));
        return (inner, outcome);
    };
    // The plugin files its own reports under their code or a vague one, and
    // they say more. Any other text may be the application's.
    let looks_own = text("error").is_some_and(|error| error.starts_with('{'))
        && (!inner.stage.is_empty() || NOTHING_RAN.contains(&inner.code.as_str()));
    let own_report = |filed: &str| looks_own && (filed == "outcome_unknown" || filed == inner.code);
    let detail = match &outcome.error {
        Some(filed) if !own_report(&filed.code) => filed.clone(),
        _ => inner,
    };
    (detail, Some(outcome))
}

/// A page script's failure says itself whether it touched the page.
fn page_outcome(report: &Map<String, Value>, detail: &WorkflowError) -> Option<ExecutionOutcome> {
    let effect = match report.get("effect").and_then(Value::as_str) {
        Some("none") => EffectStatus::None,
        _ => EffectStatus::Possible,
    };
    match report.get("dispatched")? {
        Value::Bool(false) => Some(ExecutionOutcome::not_dispatched(detail.clone())),
        Value::Bool(true) => Some(ExecutionOutcome::failed(detail.clone(), effect)),
        _ => None,
    }
}

/// `snake_case`, or the one single-word code that prefixes a text. Prose such
/// as `error` or an application's own message is not a code.
fn is_code(head: &str) -> bool {
    head == "unauthorized"
        || (head.contains('_')
            && head.starts_with(|c: char| c.is_ascii_lowercase())
            && head
                .bytes()
                .all(|b| b == b'_' || b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// Released plugins (0.17.12 and older) report a ref missing from their cache
/// as `stale_ref` or as an unknown outcome, and 0.17.6 a navigating page as a
/// plain `not_dispatched`. Nothing ran in either case.
fn precise_code(detail: &WorkflowError) -> Option<&'static str> {
    let message = detail.message.as_str();
    let ref_not_cached = message.starts_with("No snapshot refs cached")
        || (message.starts_with("Could not resolve ref=")
            && message.contains("; run snapshot again"));
    match detail.code.as_str() {
        "stale_ref" | "outcome_unknown" | "execution_failed" if ref_not_cached => {
            Some("ref_not_cached")
        }
        "not_dispatched" if message.contains("document is navigating") => Some("page_navigating"),
        _ => None,
    }
}

/// What ran, for an error that came without an outcome.
fn presumed_outcome(detail: &WorkflowError) -> Option<ExecutionOutcome> {
    let error = detail.clone();
    if error.code == "outcome_unknown" {
        Some(ExecutionOutcome::unknown(error))
    } else if error.retryable_before_dispatch || NOTHING_RAN.contains(&error.code.as_str()) {
        Some(ExecutionOutcome::not_dispatched(error))
    } else if !error.stage.is_empty() {
        // Only inspection and workflow commands name a stage without sending
        // an outcome. When they fail, they ran no action in the application.
        Some(ExecutionOutcome::failed(error, EffectStatus::None))
    } else {
        None
    }
}

fn with_stage(detail: &WorkflowError, execution: ExecutionStatus) -> WorkflowError {
    let mut detail = detail.clone();
    if detail.stage.is_empty() {
        detail.stage = match execution {
            ExecutionStatus::NotDispatched => "preparing",
            ExecutionStatus::OutcomeUnknown => "dispatching",
            ExecutionStatus::Completed | ExecutionStatus::Failed => "executing",
        }
        .into();
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;

    fn execution(error: &ConnectorError) -> Option<ExecutionStatus> {
        error.outcome().map(|outcome| outcome.execution)
    }

    fn envelope(message: &str, code: &str, execution: &str) -> String {
        json!({"error": message, "outcome": {
            "execution": execution, "verification": "not_requested", "effect": "possible",
            "error": {"code": code, "stage": "resolving", "message": message}}})
        .to_string()
    }

    #[test]
    fn plain_texts_yield_their_code_and_dispatch_state() {
        use ExecutionStatus::{NotDispatched, OutcomeUnknown};
        for (text, code, state) in [
            // This client's own texts.
            ("Not connected", "not_connected", Some(NotDispatched)),
            (
                "not_dispatched: Send failed: connection closed",
                "not_dispatched",
                Some(NotDispatched),
            ),
            (
                "WebSocket connection failed: refused",
                "connection_failed",
                Some(NotDispatched),
            ),
            (
                "outcome_unknown: Request timeout (requestId: r); remote execution may continue",
                "outcome_unknown",
                Some(OutcomeUnknown),
            ),
            (
                "ambiguous_app: 2 verified candidates",
                "ambiguous_app",
                Some(NotDispatched),
            ),
            // Behind prose, and inside another report.
            (
                "Error: unauthorized: wrong token",
                "unauthorized",
                Some(NotDispatched),
            ),
            (
                "Screenshot failed: not_dispatched: window_not_visible: hidden: minimized",
                "window_not_visible",
                Some(NotDispatched),
            ),
            (
                "Auto-connect failed: WebSocket connection failed: refused",
                "connection_failed",
                Some(NotDispatched),
            ),
            (
                r#"{"error":"outcome_unknown: Connection closed","requestKey":"k"}"#,
                "outcome_unknown",
                Some(OutcomeUnknown),
            ),
            (
                r#"{"error":{"code":"resource_busy","message":"held"}}"#,
                "resource_busy",
                Some(NotDispatched),
            ),
            // A plugin that cannot parse the request never runs it.
            (
                "Invalid request: unknown variant `inspection`, expected `ping`",
                "capability_unavailable",
                Some(NotDispatched),
            ),
            (
                "Invalid request: missing field `selector`",
                "invalid_arguments",
                Some(NotDispatched),
            ),
            // No code, or prose and application text that only look like one.
            ("boom", "execution_failed", None),
            ("", "execution_failed", None),
            ("Snapshot failed: TypeError: x", "execution_failed", None),
            ("Not connected to the database", "execution_failed", None),
            (
                "execution_failed: unauthorized: my own text",
                "execution_failed",
                None,
            ),
        ] {
            let error = ConnectorError::parse(text);
            assert_eq!(error.code(), code, "{text}");
            assert_eq!(execution(&error), state, "{text}");
            assert_eq!(error.to_string(), text);
            assert_eq!(String::from(error), text);
        }
    }

    #[test]
    fn inspection_and_workflow_reports_yield_the_outcome_they_omit() {
        use ExecutionStatus::{Failed, NotDispatched, OutcomeUnknown};
        for (report, state, message) in [
            (
                json!({"code":"capture_encode_failed","stage":"screenshot","message":"no frame"}),
                Failed,
                "no frame",
            ),
            (
                json!({"code":"run_not_found","stage":"workflow","message":"gone","retryableBeforeDispatch":false}),
                Failed,
                "gone",
            ),
            (
                json!({"code":"picker_gone","stage":"inspection","businessActionDispatched":false}),
                Failed,
                "picker_gone",
            ),
            (
                json!({"code":"capture_context_changed","stage":"screenshot","message":"moved","retryableBeforeDispatch":true}),
                NotDispatched,
                "moved",
            ),
            (
                json!({"code":"resource_busy","stage":"acquiring","message":"held"}),
                NotDispatched,
                "held",
            ),
            (
                json!({"code":"unauthorized","message":"revoked"}),
                NotDispatched,
                "revoked",
            ),
            (
                json!({"code":"outcome_unknown","stage":"screenshot","message":"channel closed"}),
                OutcomeUnknown,
                "channel closed",
            ),
        ] {
            let code = report["code"].as_str().unwrap();
            let report = report.to_string();
            for text in [report.clone(), format!("Error: {report}")] {
                let error = ConnectorError::parse(&text);
                assert_eq!(error.code(), code, "{text}");
                assert_eq!(error.to_string(), text);
                let outcome = error.into_outcome();
                assert_eq!(outcome.execution, state, "{text}");
                assert_eq!(
                    outcome.effect == EffectStatus::None,
                    state != OutcomeUnknown,
                    "{text}"
                );
                assert_eq!(outcome.error.unwrap().message, message, "{text}");
            }
            // Wrapped by a plugin or client that files every error under a
            // vague code: the report still names the reason.
            for (filed_as, state) in [("outcome_unknown", OutcomeUnknown), (code, Failed)] {
                let wire = if state == Failed { "failed" } else { filed_as };
                let text = envelope(&report, filed_as, wire);
                let error = ConnectorError::parse(&text);
                assert_eq!(error.code(), code, "{text}");
                assert_eq!(execution(&error), Some(state), "{text}");
                let detail = error.outcome().unwrap().error.as_ref().unwrap();
                assert_eq!((&*detail.code, &*detail.message), (code, message));
            }
        }
    }

    #[test]
    fn a_typed_code_is_never_replaced_by_the_applications_own_text() {
        for thrown in [
            "Not connected",
            "invalid_arguments: name is required",
            r#"{"code":"E_LOCKED","message":"unit is locked"}"#,
            r#"{"code":"unauthorized","message":"session expired"}"#,
            r#"{"code":"declined","stage":"payment","message":"card"}"#,
        ] {
            let error = ConnectorError::parse(&envelope(thrown, "execution_failed", "failed"));
            assert_eq!(error.code(), "execution_failed", "{thrown}");
            assert_eq!(execution(&error), Some(ExecutionStatus::Failed));
            assert_eq!(error.outcome().unwrap().effect, EffectStatus::Possible);
        }
        // An outcome without details names its state, and keeps the message.
        for (execution, code) in [
            ("outcome_unknown", "outcome_unknown"),
            ("not_dispatched", "not_dispatched"),
            ("completed", "execution_failed"),
        ] {
            let text = json!({"error":"Postcondition failed","outcome":{
                "execution":execution,"verification":"failed","effect":"possible"}});
            let error = ConnectorError::parse(&text.to_string());
            assert_eq!(error.code(), code);
            let detail = error.into_outcome().error.unwrap();
            assert_eq!(detail.message, "Postcondition failed");
        }
    }

    #[test]
    fn a_page_result_says_whether_it_touched_the_page() {
        use ExecutionStatus::{Failed, NotDispatched};
        for (result, code, state, effect) in [
            (
                json!({"error":"covered by #modal","code":"not_actionable","reason":"covered","dispatched":false}),
                "not_actionable",
                NotDispatched,
                EffectStatus::None,
            ),
            (
                json!({"error":"covered by #modal","dispatched":false}),
                "not_dispatched",
                NotDispatched,
                EffectStatus::None,
            ),
            (
                json!({"error":"covered by #modal","code":"postcondition_failed","dispatched":true}),
                "postcondition_failed",
                Failed,
                EffectStatus::Possible,
            ),
            (
                json!({"error":"covered by #modal","dispatched":true,"effect":"none"}),
                "execution_failed",
                Failed,
                EffectStatus::None,
            ),
        ] {
            let error = ConnectorError::parse(&result.to_string());
            assert_eq!(error.code(), code, "{result}");
            let outcome = error.into_outcome();
            assert_eq!((outcome.execution, outcome.effect), (state, effect));
            let detail = outcome.error.unwrap();
            assert_eq!(detail.message, "covered by #modal");
            assert_eq!(detail.reason.as_deref(), result["reason"].as_str());
        }
    }

    #[test]
    fn a_ref_the_plugin_never_had_is_told_apart_from_a_stale_one() {
        for message in [
            "No snapshot refs cached for window 'main'. Run webview_dom_snapshot(mode:'ai') again.",
            "Could not resolve ref=e5 in window main; run snapshot again.",
        ] {
            for text in [
                message.to_string(),
                envelope(message, "stale_ref", "not_dispatched"),
                envelope(message, "outcome_unknown", "outcome_unknown"),
            ] {
                let error = ConnectorError::parse(&text);
                assert_eq!(error.code(), "ref_not_cached", "{text}");
                assert_eq!(execution(&error), Some(ExecutionStatus::NotDispatched));
                assert_eq!(error.outcome().unwrap().effect, EffectStatus::None);
                assert_eq!(error.to_string(), text);
            }
        }
        for message in [
            "ref=e5 no longer matches an element; run snapshot again.",
            "Could not resolve ref=e5 in window main",
        ] {
            let error = ConnectorError::parse(&envelope(message, "stale_ref", "not_dispatched"));
            assert_eq!(error.code(), "stale_ref", "{message}");
        }
        let navigating = r#"{"code":"not_dispatched","message":"not_dispatched: Target document is navigating (requestId: r)"}"#;
        let error = ConnectorError::parse(navigating);
        assert_eq!(error.code(), "page_navigating");
        assert_eq!(execution(&error), Some(ExecutionStatus::NotDispatched));
    }

    #[test]
    fn replies_keep_the_text_callers_already_know() {
        let outcome = json!({"execution":"not_dispatched","verification":"not_requested",
            "effect":"none","error":{"code":"not_actionable","stage":"resolving",
            "message":"disabled","retryableBeforeDispatch":true,"reason":"disabled"}});
        let error = ConnectorError::from_reply(&json!("disabled"), Some(&outcome));
        assert_eq!(
            error.to_string(),
            json!({"error":"disabled","outcome":outcome}).to_string()
        );
        assert_eq!(error.code(), "not_actionable");
        let detail = error.outcome().unwrap().error.as_ref().unwrap();
        assert_eq!(serde_json::to_value(detail).unwrap(), outcome["error"]);

        let error = ConnectorError::from_reply(&json!("boom"), None);
        assert_eq!(error.to_string(), "boom");
        assert_eq!(error.outcome(), None);
        let outcome = error.into_outcome();
        assert_eq!(outcome.execution, ExecutionStatus::Failed);
        assert_eq!(outcome.effect, EffectStatus::Possible);
        assert_eq!(outcome.error.unwrap().to_string(), "execution_failed: boom");
        assert_eq!(
            ConnectorError::from_reply(&json!(7), None).to_string(),
            "Unknown error"
        );
    }
}
