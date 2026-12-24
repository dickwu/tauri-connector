//! `execute_js`: page deadlines, CSP hints and eval error facts.

use super::*;

/// Default page-side deadline for `execute_js`.
pub const DEFAULT_EVAL_TIMEOUT_MS: u64 = 30_000;
/// Upper bound for a caller-supplied `execute_js` deadline (10 minutes).
pub const MAX_EVAL_TIMEOUT_MS: u64 = 600_000;

/// Runs a caller's script, or compiles it for one that runs it repeatedly.
pub(super) const EVAL_JS: &str = include_str!("../../js/eval.js");

pub async fn execute_js(
    id: &str,
    script: &str,
    window_id: &str,
    timeout_ms: Option<u64>,
    read_only: bool,
    bridge: &Bridge,
) -> Response {
    if script.trim().is_empty() {
        return Response::not_dispatched(
            id.to_string(),
            "invalid_arguments",
            "script is empty; pass the JavaScript to evaluate",
        );
    }
    let timeout_ms = timeout_ms
        .unwrap_or(DEFAULT_EVAL_TIMEOUT_MS)
        .clamp(1, MAX_EVAL_TIMEOUT_MS);
    let page_script = eval_page_script(script, timeout_ms);
    let request_id = uuid::Uuid::new_v4().to_string();
    match bridge
        .execute_page_script(
            &page_script,
            bridge_deadline_ms(timeout_ms),
            window_id,
            &request_id,
            None,
        )
        .await
    {
        Ok(result) => Response::success(id.to_string(), result),
        Err(e) => {
            let mut outcome = eval_error_outcome(e, timeout_ms);
            if read_only {
                read_only_outcome(&mut outcome);
            }
            csp_eval_hint(&mut outcome, bridge.eval_blocked(window_id).await);
            Response::outcome_error(id.to_string(), outcome)
        }
    }
}

/// A read the caller declared side-effect free: whatever happened, nothing
/// was written, so the outcome never quarantines a resource.
pub(super) fn read_only_outcome(outcome: &mut ExecutionOutcome) {
    use connector_client::outcome::{EffectStatus, ExecutionStatus};
    outcome.effect = EffectStatus::None;
    if outcome.execution == ExecutionStatus::OutcomeUnknown {
        outcome.execution = ExecutionStatus::Failed;
        outcome
            .warnings
            .push("read-only command: nothing was quarantined; retry once the page settles".into());
    }
}

/// Marks the page-side deadline rejections produced by `js/eval.js`.
const EVAL_TIMEOUT_MARK: &str = "connector_eval_timeout";
/// Ends the rejection of a script that the page got to only at its deadline.
const EVAL_NOT_RUN: &str = "so it did not run";

/// The bridge waits a little longer than the page so a page-side timeout
/// arrives first; it only fires on its own for a blocked main thread.
fn bridge_deadline_ms(timeout_ms: u64) -> u64 {
    timeout_ms + (timeout_ms / 4).clamp(250, 1_000)
}

/// Under a CSP without 'unsafe-eval' the connector compiles the caller's
/// script natively, but code inside it that calls eval/new Function still
/// fails; name that clearly instead of a bare EvalError.
fn csp_eval_hint(outcome: &mut ExecutionOutcome, eval_blocked: Option<bool>) {
    let Some(error) = outcome.error.as_mut() else {
        return;
    };
    let message = error.message.to_ascii_lowercase();
    let eval_refused = message.contains("evalerror")
        || message.contains("unsafe-eval")
        || message.contains("code generation from strings")
        || (message.contains("content security policy") && message.contains("eval"));
    if eval_refused {
        error.code = "csp_blocks_eval".into();
        error.message = format!(
            "{} (csp_blocks_eval: the page's Content Security Policy forbids eval/new Function inside the script; the connector already runs your script without eval, so avoid string compilation in it, or allow 'unsafe-eval' in a dev-only CSP)",
            error.message
        );
    } else if eval_blocked == Some(true)
        && error.message.contains(crate::bridge::PAGE_SCRIPT_SYNTAX)
    {
        outcome
            .warnings
            .push("The page CSP blocks eval: multi-statement scripts need an explicit `return` for a value".into());
    }
}

/// The caller's script in every page form. When the page's CSP blocks
/// string compilation the script is inlined as code: as an expression, or as
/// an async function body (statement lists need an explicit `return`).
fn eval_page_script(script: &str, timeout_ms: u64) -> crate::bridge::PageScript {
    let runner = EVAL_JS.trim_end();
    // The page settles at the requested time, so that the reply carries its
    // effect evidence, and does not start a script that it gets to later.
    let ends_at = now_ms() + timeout_ms;
    let run =
        |source: &str| format!("{runner}({source},{timeout_ms},\"{EVAL_TIMEOUT_MARK}\",{ends_at})");
    let mut inline = vec![
        run(&format!("async () => (\n{script}\n)")),
        run(&format!("async () => {{\n{script}\n}}")),
    ];
    // `function f() {}` and a list on the next line also parse as one
    // expression, in which the list is an index into the function.
    if starts_with_declaration(script) {
        inline.reverse();
    }
    let source = serde_json::to_string(script).expect("script serializes");
    crate::bridge::PageScript::with_inline(run(&source), inline)
}

/// Whether a function or a class comes first, after blanks and comments.
fn starts_with_declaration(script: &str) -> bool {
    static DECLARATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let mut code = script.trim_start();
    while let Some((start, comment)) = code.split_at_checked(2) {
        let end = match start {
            "//" => "\n",
            "/*" => "*/",
            _ => break,
        };
        let rest = comment.split_once(end).map_or("", |(_, rest)| rest);
        code = rest.trim_start();
    }
    DECLARATION
        .get_or_init(|| {
            regex::Regex::new(r"^(?:(?:async\s+)?function|class)(?:[^\w$]|$)")
                .expect("declaration pattern compiles")
        })
        .is_match(code)
}

/// A script still pending at its deadline is a timeout, not an unknown
/// transport failure. With no IPC/network dispatch observed the lease is
/// released (effect none); otherwise it stays quarantined as before.
pub(super) fn eval_error_outcome(error: BridgeError, timeout_ms: u64) -> ExecutionOutcome {
    if let BridgeError::ExecutionFailed {
        request_id,
        error: message,
        effect,
    } = &error
        && tauri_acl_denial(message)
    {
        let mut outcome = ipc_denied_outcome(request_id, message);
        // The refused command did not run, but the script may have written
        // something before it.
        outcome.effect = *effect;
        return outcome;
    }
    let page_says = |text: &str| matches!(&error, BridgeError::ExecutionFailed { error, .. } if error.contains(text));
    let timed_out = page_says(EVAL_TIMEOUT_MARK);
    if timed_out && page_says(EVAL_NOT_RUN) {
        let mut outcome = bridge_error_outcome(error);
        outcome.error = Some(WorkflowError::new(
            "execution_timeout",
            "executing",
            format!(
                "The page got to the script only after {timeout_ms} ms (execution_timeout), {EVAL_NOT_RUN}; you can send it again"
            ),
        ));
        return outcome;
    }
    let mut outcome = bridge_error_outcome(error);
    if timed_out {
        let none = outcome.effect == connector_client::outcome::EffectStatus::None;
        let message = if none {
            format!(
                "Script did not settle within {timeout_ms} ms (execution_timeout). No IPC, mutating fetch/XHR, beacon or WebSocket send was observed, so nothing was quarantined; raise --timeout / timeout_ms for slow reads"
            )
        } else {
            // js/eval.js only rejects while no effect is observed, so this is the
            // narrow race of an effect starting at the deadline. The page already
            // answered, so no late result will lift the quarantine.
            outcome.execution = connector_client::outcome::ExecutionStatus::OutcomeUnknown;
            format!(
                "Script did not settle within {timeout_ms} ms (execution_timeout) after it may have dispatched IPC or network effects; the resource stays quarantined until `resources release` after you check the app"
            )
        };
        outcome.error = Some(WorkflowError::new(
            "execution_timeout",
            "executing",
            message,
        ));
        outcome.warnings.push(
            "The page promise may still be running; work it does after the deadline is not observed"
                .into(),
        );
    }
    outcome
}

// ============ Resource quarantine ============

#[cfg(test)]
mod tests {

    #[test]
    fn a_timed_out_read_only_eval_is_a_clear_timeout_without_quarantine() {
        use crate::bridge::BridgeError;
        use connector_client::outcome::{EffectStatus, ExecutionStatus};
        let failed = |effect| BridgeError::ExecutionFailed {
            request_id: "req".into(),
            error: format!(
                "{}: script still pending after 750 ms",
                super::EVAL_TIMEOUT_MARK
            ),
            effect,
        };
        let outcome = super::eval_error_outcome(failed(EffectStatus::None), 1000);
        assert_eq!(outcome.execution, ExecutionStatus::Failed);
        assert_eq!(outcome.effect, EffectStatus::None);
        let error = outcome.error.as_ref().unwrap();
        assert_eq!(error.code, "execution_timeout");
        assert!(error.message.contains("1000 ms"));
        assert!(error.message.contains("nothing was quarantined"));
        let response = crate::protocol::Response::outcome_error("id".into(), outcome);
        assert!(!response.requires_quarantine());

        let possible = super::eval_error_outcome(failed(EffectStatus::Possible), 1000);
        assert_eq!(possible.error.as_ref().unwrap().code, "execution_timeout");
        assert_eq!(possible.execution, ExecutionStatus::OutcomeUnknown);
        let response = crate::protocol::Response::outcome_error("id".into(), possible);
        assert!(response.requires_quarantine());

        // A script that threw is over, whatever it wrote before.
        for effect in [EffectStatus::None, EffectStatus::Possible] {
            let thrown = super::eval_error_outcome(
                BridgeError::ExecutionFailed {
                    request_id: "req".into(),
                    error: "boom".into(),
                    effect,
                },
                1000,
            );
            assert_eq!(thrown.error.as_ref().unwrap().code, "execution_failed");
            assert_eq!(thrown.execution, ExecutionStatus::Failed);
            assert_eq!(thrown.effect, effect);
            let response = crate::protocol::Response::outcome_error("id".into(), thrown);
            assert!(!response.requires_quarantine());
        }
    }

    #[test]
    fn a_declaration_is_found_behind_blanks_and_comments_only() {
        for script in [
            "function f() {}",
            "async function f() {}",
            "class A {}",
            " // 中文\n/* b */ function f() {}",
        ] {
            assert!(super::starts_with_declaration(script), "{script}");
        }
        for script in [
            "functional()",
            "class中 = 1",
            "function$()",
            "f(); function f() {}",
            "/* a */ call(1, /* b */ function () { return 2 })",
            "// function f() {}",
            "/* class A {}",
            "中",
            "/",
            "",
        ] {
            assert!(!super::starts_with_declaration(script), "{script}");
        }
    }

    /// Every call passes the checks of a script's text. With a Unicode `\b` in
    /// their patterns one Chinese character made each call 30 to 90 ms slower.
    #[test]
    fn text_outside_ascii_does_not_slow_a_call_down() {
        let fastest = |word: &str| {
            let script = format!(
                "/* a */ location.href; {}",
                format!("f('{word}');").repeat(4_000)
            );
            let time = || {
                let started = std::time::Instant::now();
                super::eval_page_script(&script, 1000).gated(None);
                started.elapsed()
            };
            (0..5).map(|_| time()).min().unwrap()
        };
        let (ascii, chinese) = (fastest("abcdef"), fastest("中文"));
        assert!(chinese < ascii * 3, "{chinese:?} against {ascii:?}");
    }

    #[tokio::test]
    async fn a_script_declared_read_only_never_closes_the_window() {
        use connector_client::outcome::{EffectStatus, ExecutionStatus};
        for (read_only, execution, effect) in [
            (true, ExecutionStatus::Failed, EffectStatus::None),
            (
                false,
                ExecutionStatus::OutcomeUnknown,
                EffectStatus::Possible,
            ),
        ] {
            let (bridge, mut scripts) = crate::bridge::test_queued_bridge().await;
            let call = super::execute_js("1", "load()", "main", None, read_only, &bridge);
            tokio::pin!(call);
            let response = loop {
                tokio::select! {
                    response = &mut call => break response,
                    // Still pending at its deadline, after it may have written.
                    Some(script) = scripts.recv() => {
                        let script: serde_json::Value = serde_json::from_str(&script).unwrap();
                        let answer = serde_json::json!({
                            "id": script["id"],
                            "error": super::EVAL_TIMEOUT_MARK,
                            "effect": "possible",
                        });
                        crate::bridge::test_page_message(&bridge, answer).await;
                    }
                }
            };
            assert_eq!(response.requires_quarantine(), !read_only);
            let outcome = response.outcome.unwrap();
            assert_eq!((outcome.execution, outcome.effect), (execution, effect));
        }
    }

    #[test]
    fn user_eval_runs_under_a_csp_that_blocks_eval() {
        use serde_json::json;
        // The time of a script starts here, before node does.
        let scripts = |source: &str, id: &str, event: Option<&str>| {
            crate::bridge::test_native_scripts(&super::eval_page_script(source, 60_000), id, event)
        };
        let mut cases = Vec::new();
        // Read as one expression, the list would be an index into the function.
        let declared = "// c\nfunction twice(v) { window.got = v * 2 }\n[4].forEach(twice)";
        for (page, strings) in [("open", true), ("csp", false)] {
            cases.push(json!({
                "id": format!("declared-{page}"),
                "strings": strings,
                "scripts": scripts(declared, "first", Some("evt")),
                "then": scripts("window.got", "second", Some("evt")),
            }));
        }
        for (key, source) in [
            ("expr", "1 + 1"),
            ("await", "await Promise.resolve(3)"),
            ("ret", "return 5"),
            ("stmts", "const a = 1; return a + 1"),
            ("object", "({ title: 'x' })"),
            ("comment", "7 // trailing comment"),
            ("bad", ")("),
        ] {
            cases.push(json!({"id": format!("ws-{key}"), "strings": false, "scripts": scripts(source, key, None)}));
            cases.push(json!({"id": format!("ev-{key}"), "strings": false, "scripts": scripts(source, key, Some("evt"))}));
        }
        // With eval allowed the devtools-like completion value still works.
        cases.push(json!({"id": "allowed", "strings": true, "scripts": scripts("const a = 1; a + 1", "z", Some("evt"))}));
        // Async scripts return their last expression too (R2 0.17.6:
        // `await …; "x"` returned null).
        for (key, source) in [
            ("async-last", "await Promise.resolve(1); \"x\""),
            ("async-newline", "const a = await Promise.resolve(2)\na * 3"),
            ("async-block", "for (const x of [1]) { await x; }\n'done'"),
            ("async-string", "const s = 'a;b'; await null; s // c"),
            (
                "async-continued",
                "const a = await Promise.resolve(1);\nconst b = a\n  + 1\nb",
            ),
            ("async-return", "await null; return 5"),
        ] {
            cases.push(
                json!({"id": key, "strings": true, "scripts": scripts(source, key, Some("evt"))}),
            );
        }
        let Some(out) = crate::bridge::run_native_harness(&json!(cases)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for prefix in ["ws", "ev"] {
            for (key, expected) in [
                ("expr", json!(2)),
                ("await", json!(3)),
                ("ret", json!(5)),
                ("stmts", json!(2)),
                ("object", json!({"title": "x"})),
                ("comment", json!(7)),
            ] {
                let reply = &out[format!("{prefix}-{key}")];
                assert_eq!(reply["result"], expected, "{prefix}-{key}: {reply}");
            }
            let bad = &out[format!("{prefix}-bad")];
            let error = bad["error"].as_str().unwrap_or_default();
            assert!(
                error.contains(crate::bridge::PAGE_SCRIPT_SYNTAX),
                "{prefix}-bad: {bad}"
            );
            assert_eq!(bad["effect"], "none", "{prefix}-bad: {bad}");
        }
        assert_eq!(out["allowed"]["result"], json!(2), "{}", out["allowed"]);
        for page in ["open", "csp"] {
            let reply = &out[format!("declared-{page}")];
            assert_eq!(reply["then"]["result"], json!(8), "{page}: {reply}");
        }
        for (key, expected) in [
            ("async-last", json!("x")),
            ("async-newline", json!(6)),
            ("async-block", json!("done")),
            ("async-string", json!("a;b")),
            ("async-continued", json!(2)),
            ("async-return", json!(5)),
        ] {
            assert_eq!(out[key]["result"], expected, "{key}: {}", out[key]);
        }
    }

    #[test]
    fn the_page_deadline_precedes_the_bridge_deadline() {
        assert_eq!(super::bridge_deadline_ms(2000), 2500);
        assert_eq!(super::bridge_deadline_ms(30_000), 31_000);
        assert_eq!(super::bridge_deadline_ms(100), 350);
        let mut outcome = connector_client::outcome::ExecutionOutcome::not_dispatched(
            connector_client::outcome::WorkflowError::new(
                "execution_failed",
                "executing",
                "EvalError: Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an allowed source",
            ),
        );
        super::csp_eval_hint(&mut outcome, Some(true));
        assert_eq!(outcome.error.unwrap().code, "csp_blocks_eval");
    }

    #[test]
    fn a_script_that_the_page_gets_to_too_late_does_not_run() {
        use crate::bridge::{BridgeError, test_native_scripts};
        use connector_client::outcome::{EffectStatus, ExecutionStatus};
        use serde_json::json;
        let scripts = |source: &str, id: &str| {
            test_native_scripts(&super::eval_page_script(source, 5_000), id, Some("evt"))
        };
        // The page's clock stands still, however long node takes to start.
        let clock = |at: u64| format!("window.__CONNECTOR_BOOTSTRAP__ = {{ now: () => {at} }};");
        let start = clock(super::now_ms());
        let mut cases = Vec::new();
        for (page, strings) in [("open", true), ("csp", false)] {
            for time in ["in-time", "late"] {
                let script = scripts("window.ran = true", "first");
                let end = clock(super::now_ms() + 5_000);
                let now = if time == "late" { end } else { start.clone() };
                let check = scripts("window.ran === true", "second");
                let first = [vec![now], script].concat();
                let then = [vec![start.clone()], check].concat();
                cases.push(json!({
                    "id": format!("{page}-{time}"),
                    "strings": strings,
                    "scripts": first,
                    "then": then,
                }));
            }
        }
        let Some(out) = crate::bridge::run_native_harness(&json!(cases)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for page in ["open", "csp"] {
            let in_time = &out[format!("{page}-in-time")];
            assert_eq!(in_time["result"], true, "{page}: {in_time}");
            assert_eq!(in_time["then"]["result"], true, "{page}: {in_time}");
            let late = &out[format!("{page}-late")];
            assert_eq!(late["effect"], "none", "{page}: {late}");
            assert_eq!(late["then"]["result"], false, "{page}: {late}");
            let outcome = super::eval_error_outcome(
                BridgeError::ExecutionFailed {
                    request_id: "req".into(),
                    error: late["error"].as_str().unwrap().into(),
                    effect: EffectStatus::None,
                },
                5_000,
            );
            assert_eq!(outcome.execution, ExecutionStatus::Failed);
            assert_eq!(outcome.effect, EffectStatus::None);
            assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
            let error = outcome.error.unwrap();
            assert_eq!(error.code, "execution_timeout");
            assert!(error.message.contains("only after 5000 ms"), "{error}");
            assert!(error.message.contains("did not run"), "{error}");
        }
    }

    #[test]
    fn an_eval_stopped_by_a_tauri_acl_denial_is_not_quarantined() {
        use crate::bridge::BridgeError;
        use crate::protocol::Response;
        use connector_client::outcome::EffectStatus;
        // R2 0.17.7: getCurrentWindow().minimize() without the permission
        // reported effect:possible and quarantined backend + UI.
        let denial = "window.minimize not allowed. Permissions associated with this command: core:window:allow-minimize";
        for message in [
            denial.to_string(),
            format!("Error: {denial}"),
            "Uncaught (in promise) plugin:fs|read not allowed on window \"main\", webview \"main\""
                .into(),
            "dialog.open not allowed. Plugin not found".into(),
            "Command save_file not found".into(),
        ] {
            // The script may have written something before the refused call.
            for effect in [EffectStatus::None, EffectStatus::Possible] {
                let outcome = super::eval_error_outcome(
                    BridgeError::ExecutionFailed {
                        request_id: "req-acl".into(),
                        error: message.clone(),
                        effect,
                    },
                    30_000,
                );
                assert_eq!(outcome.effect, effect, "{message}");
                assert_eq!(outcome.error.as_ref().unwrap().code, "ipc_not_allowed");
                assert_eq!(outcome.dispatch["commandExecuted"], false);
                let response = Response::outcome_error("1".into(), outcome);
                assert!(!response.requires_quarantine(), "{message}");
            }
        }
        // A command's own failure still keeps its possible effect.
        for message in [
            "disk full: save_file not allowed to grow",
            "TypeError: x is not a function",
        ] {
            let outcome = super::eval_error_outcome(
                BridgeError::ExecutionFailed {
                    request_id: "req-x".into(),
                    error: message.into(),
                    effect: EffectStatus::Possible,
                },
                30_000,
            );
            assert_eq!(outcome.effect, EffectStatus::Possible, "{message}");
        }
    }
}
