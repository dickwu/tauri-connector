//! The log that `ipc_monitor` keeps in `ipc.log`: a line when a call starts and
//! one when it ends. The host writes both, so a call that never returns, or
//! whose page goes away, still shows.
use super::{CaptureService, explain, log_queue::LogQueue, now_ms, transient, unobserved};
use crate::bridge::Bridge;
use crate::handlers::{bridge_error_outcome, js_string};
use crate::state::PluginState;
use connector_client::outcome::{EffectStatus, ExecutionOutcome, ExecutionStatus, WorkflowError};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};

/// The page checks its own hook for 1.5 s, after a check that is already
/// running, or takes as long to hand over what it recorded.
const PAGE_TIMEOUT_MS: u64 = 5_000;
/// The page checks its hook for 1 s and hands over its calls in 1.5 s.
const CHECK_TIMEOUT_MS: u64 = 2_500;
/// Calls of one page that are remembered until they end, and as many that have.
const OPEN_CALLS: usize = 1000;
const INTERRUPTED: &str = "observation_interrupted";

/// The log of one window's calls.
#[derive(Default)]
pub(super) struct Monitor {
    /// What the user asked for. It outlives the page.
    desired: bool,
    /// Whether the current page records its calls. Only the page can say so.
    applied: Option<bool>,
    page_epoch: Option<String>,
    acknowledged_at: Option<u64>,
    /// Why the page does not record, or did not answer.
    problem: Option<WorkflowError>,
    /// What the current page has to name to be heard.
    token: Option<String>,
    /// The way to the page.
    bridge: Option<Bridge>,
    /// The first line of each call that has not ended, oldest first.
    open: VecDeque<(String, Value)>,
    /// The ids of calls that have ended, oldest first. The report of a start
    /// can arrive after that of the end, and a page can send a report again.
    ended: VecDeque<String>,
    dropped: u64,
    /// The part of `dropped` that the current page counted.
    page_dropped: u64,
    /// Pages that went away while they were logged. The last calls of each may
    /// be missing: WebKit sends nothing for a page that is being left.
    page_gaps: u64,
}

fn answered(window: &str, reply: &Value) -> bool {
    reply["windowId"] == window
        && reply["applied"].is_boolean()
        && reply["pageEpoch"].as_str().is_some_and(|v| !v.is_empty())
}

fn interrupted(mut line: Value) -> Value {
    line["status"] = INTERRUPTED.into();
    line
}

impl Monitor {
    fn wanted(&self) -> bool {
        self.desired && self.applied != Some(true) && self.problem.as_ref().is_none_or(transient)
    }

    fn note(&mut self, window: &str, result: &Result<Value, Box<ExecutionOutcome>>) {
        let (reply, problem) = match result {
            // A page that stops says why calls were missed until then.
            Ok(reply) => (
                reply,
                reply["reason"].is_string().then(|| unobserved(reply)),
            ),
            Err(outcome) => (&outcome.data, outcome.error.clone()),
        };
        let answered = answered(window, reply);
        self.applied = answered.then(|| reply["applied"] == true);
        self.page_epoch = reply["pageEpoch"].as_str().map(str::to_owned);
        self.acknowledged_at = answered.then(now_ms);
        self.problem = problem;
    }

    /// The page is gone or was told to stop: close its open calls.
    fn detach(&mut self) -> Vec<Value> {
        self.token = None;
        self.applied = None;
        self.page_epoch = None;
        self.acknowledged_at = None;
        self.problem = None;
        self.page_dropped = 0;
        self.ended.clear();
        self.open
            .drain(..)
            .map(|(_, line)| interrupted(line))
            .collect()
    }

    /// A page reports how many calls it has lost so far.
    fn count_dropped(&mut self, report: &Value) {
        let dropped = report["dropped"].as_u64().unwrap_or(0);
        self.dropped += dropped.saturating_sub(self.page_dropped);
        self.page_dropped = dropped.max(self.page_dropped);
    }

    /// The lines for what a page reports.
    fn record(&mut self, window: &str, batch: &Value) -> Vec<Value> {
        self.count_dropped(batch);
        let calls = batch["calls"].as_array().map_or(&[][..], Vec::as_slice);
        if let Some(reason) = batch["lost"].as_str() {
            self.applied = Some(false);
            self.problem = Some(unobserved(&json!({ "reason": reason })));
        } else if self.applied.is_none() && !calls.is_empty() {
            // The page's own answer was lost, but it does record.
            self.applied = Some(true);
            self.problem = None;
        }
        let mut lines = Vec::new();
        for call in calls.iter().take(50) {
            self.record_call(window, call, &mut lines);
        }
        lines
    }

    fn record_call(&mut self, window: &str, call: &Value, lines: &mut Vec<Value>) {
        let text = |key: &str, limit| call[key].as_str().filter(|text| text.len() <= limit);
        let status = text("status", 32)
            .filter(|status| ["started", "succeeded", "failed", INTERRUPTED].contains(status));
        let (Some(id), Some(command), Some(status)) =
            (text("id", 128), text("command", 1024), status)
        else {
            return;
        };
        // The end has said everything, including how the call began.
        if self.ended.iter().any(|ended| ended == id) {
            return;
        }
        let open = self.open.iter().position(|(open, _)| open == id);
        let mut line = open
            .and_then(|index| self.open.remove(index))
            .map_or_else(|| first_line(window, id, command, call), |(_, line)| line);
        if status == "started" {
            if self.open.len() == OPEN_CALLS {
                lines.extend(self.open.pop_front().map(|(_, line)| interrupted(line)));
            }
            self.open.push_back((id.into(), line.clone()));
        } else {
            line["status"] = status.into();
            line["duration_ms"] = call["durationMs"]
                .as_f64()
                .map(|ms| ms.round() as u64)
                .into();
            line["error"] = call["error"].clone();
            cut(&mut line, "error", call["errorLength"].as_u64());
            if self.ended.len() == OPEN_CALLS {
                self.ended.pop_front();
            }
            self.ended.push_back(id.into());
        }
        lines.push(line);
    }

    fn report(&self, window: &str) -> Value {
        let mut report = json!({
            "windowId": window,
            "desired": self.desired,
            "applied": self.applied,
            "pageEpoch": self.page_epoch,
            "acknowledgedAt": self.acknowledged_at,
        });
        for (field, count) in [("droppedCalls", self.dropped), ("pageGaps", self.page_gaps)] {
            if count > 0 {
                report[field] = count.into();
            }
        }
        if let Some(problem) = &self.problem {
            explain(&mut report, problem);
        }
        report
    }
}

/// The line that says a call started, from the page's first word about it.
fn first_line(window: &str, id: &str, command: &str, call: &Value) -> Value {
    let length = call["argsLength"].as_u64();
    let args = match &call["args"] {
        // The JSON that Tauri sent, unless the page had to cut it.
        Value::String(text) if length.is_none() => {
            serde_json::from_str(text).unwrap_or_else(|_| text.as_str().into())
        }
        other => other.clone(),
    };
    let mut line = json!({
        "id": id,
        "command": command,
        "args": args,
        "timestamp": call["timestamp"].as_u64().unwrap_or_else(now_ms),
        "duration_ms": null,
        "error": null,
        "window_id": window,
        "status": "started",
    });
    cut(&mut line, "args", length);
    if call["startup"] == true {
        line["startup"] = true.into();
    }
    line
}

/// Say that a field was cut, and how long it was.
pub(super) fn cut(line: &mut Value, field: &str, length: Option<u64>) {
    if let Some(length) = length {
        line[format!("{field}_truncated")] = true.into();
        line[format!("{field}_length")] = length.into();
    }
}

/// Has the page of `window` log its calls under `token`, or stop without one.
/// For a `check` it only says whether they still reach the log.
async fn ask_page(
    bridge: &Bridge,
    window: &str,
    token: Option<&str>,
    check: bool,
) -> Result<Value, Box<ExecutionOutcome>> {
    let (install, timeout_ms) = if check {
        ("null", CHECK_TIMEOUT_MS)
    } else {
        (concat!("(", include_str!("page.js"), ")"), PAGE_TIMEOUT_MS)
    };
    // Tests run the script in Node, which may take long to start.
    let timeout_ms = if cfg!(test) { 60_000 } else { timeout_ms };
    let script = format!(
        "({})({}, {}, {}, {install})",
        include_str!("../../js/ipc-monitor.js"),
        js_string(window),
        json!(token),
        js_string(&uuid::Uuid::new_v4().to_string()),
    );
    let reply = bridge
        .execute_js_for_window_typed(&script, timeout_ms, window)
        .await;
    let mut outcome = match reply {
        Ok(reply) if answered(window, &reply) && reply["applied"] == token.is_some() => {
            return Ok(reply);
        }
        Ok(reply) => {
            let mut outcome = ExecutionOutcome::failed(unobserved(&reply), EffectStatus::None);
            outcome.data = reply;
            outcome
        }
        Err(cause) => bridge_error_outcome(cause),
    };
    // Only the connector's own hook is at stake, never the app's data.
    outcome.effect = EffectStatus::None;
    Err(Box::new(outcome))
}

impl CaptureService {
    fn monitors(&self) -> std::sync::MutexGuard<'_, HashMap<String, Monitor>> {
        self.monitors.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write_calls(&self, lines: Vec<Value>) {
        if let Some(log) = self.ipc_log.get() {
            log.push(lines);
        }
    }

    /// Start or stop the log of a window's calls. Sends its page one script.
    pub(crate) async fn set_monitor(
        &self,
        window: &str,
        on: bool,
        state: &PluginState,
        bridge: &Bridge,
    ) -> ExecutionOutcome {
        let before = {
            let mut monitors = self.monitors();
            let monitor = monitors.entry(window.into()).or_default();
            if on && !monitor.desired {
                (monitor.dropped, monitor.page_gaps) = (0, 0);
            }
            std::mem::replace(&mut monitor.desired, on)
        };
        let result = if on {
            self.start_log(window, state, bridge).await
        } else {
            self.stop_log(window, bridge).await
        };
        let mut monitors = self.monitors();
        let monitor = monitors.entry(window.into()).or_default();
        let (reply, mut outcome) = match result {
            Ok(reply) => {
                let mut outcome = ExecutionOutcome::completed(Value::Null, EffectStatus::Confirmed);
                outcome.effect_scope = Some("page_monitor_flag".into());
                (reply, outcome)
            }
            Err(outcome) => {
                // Said to have done nothing, a start must not work later on.
                if on && outcome.execution == ExecutionStatus::NotDispatched {
                    monitor.desired = before;
                }
                (outcome.data.clone(), *outcome)
            }
        };
        outcome.data = monitor.report(window);
        outcome.data["monitoring"] = (monitor.applied == Some(true)).into();
        for field in ["transport", "startupCalls", "drainConfirmed"] {
            if let Some(value) = reply.get(field) {
                outcome.data[field] = value.clone();
            }
        }
        outcome
    }

    /// Tell the page to log its calls. Telling it again changes nothing.
    pub(super) async fn start_log(
        &self,
        window: &str,
        state: &PluginState,
        bridge: &Bridge,
    ) -> Result<Value, Box<ExecutionOutcome>> {
        self.ipc_log
            .get_or_init(|| LogQueue::new(state.ipc_writer.clone()));
        let token = {
            let mut monitors = self.monitors();
            let monitor = monitors.entry(window.into()).or_default();
            monitor.bridge = Some(bridge.clone());
            let new = || uuid::Uuid::new_v4().to_string();
            monitor.token.get_or_insert_with(new).clone()
        };
        let result = ask_page(bridge, window, Some(&token), false).await;
        let mut monitors = self.monitors();
        let monitor = monitors.entry(window.into()).or_default();
        if monitor.token.as_ref() != Some(&token) {
            return Err(Box::new(ExecutionOutcome::failed(
                WorkflowError::new(
                    "target_changed",
                    "verifying",
                    "The page was replaced meanwhile. Its successor is told to log its calls when it is ready",
                ),
                EffectStatus::None,
            )));
        }
        monitor.note(window, &result);
        if let Ok(reply) = &result {
            monitor.count_dropped(reply);
        }
        result
    }

    /// Have the pages say whether their calls still reach the log. An app can
    /// replace the function that the hook wraps, and Tauri can change to a
    /// transport that hides its calls: nobody tells the host. A page that has
    /// said no is asked again only by the next start, because its log has a gap.
    pub(crate) async fn check_monitors(&self) {
        let pages: Vec<_> = self
            .monitors()
            .iter()
            .filter(|(_, monitor)| monitor.desired && monitor.applied != Some(false))
            .filter_map(|(window, monitor)| {
                Some((
                    window.clone(),
                    monitor.token.clone()?,
                    monitor.bridge.clone()?,
                ))
            })
            .collect();
        join_all(pages.iter().map(|(window, token, bridge)| async move {
            let result = ask_page(bridge, window, Some(token), true).await;
            if let Some(monitor) = self
                .monitors()
                .get_mut(window)
                .filter(|monitor| monitor.token.as_ref() == Some(token))
            {
                monitor.note(window, &result);
                // A report can have failed while the page was asked.
                monitor.count_dropped(result.as_ref().unwrap_or_else(|failed| &failed.data));
            }
        }))
        .await;
    }

    async fn stop_log(
        &self,
        window: &str,
        bridge: &Bridge,
    ) -> Result<Value, Box<ExecutionOutcome>> {
        // The page hands over what it has recorded before it answers.
        let result = ask_page(bridge, window, None, false).await;
        let mut monitors = self.monitors();
        let monitor = monitors.entry(window.into()).or_default();
        if let Ok(reply) = &result {
            monitor.count_dropped(reply);
        }
        self.write_calls(monitor.detach());
        monitor.note(window, &result);
        result
    }

    /// Calls that a page reports. `false` tells it to stop.
    pub(super) fn record_calls(&self, window: &str, batch: &Value) -> bool {
        let mut monitors = self.monitors();
        let Some(monitor) = monitors
            .get_mut(window)
            .filter(|monitor| monitor.token.is_some() && batch["token"] == json!(monitor.token))
        else {
            return false;
        };
        self.write_calls(monitor.record(window, batch));
        true
    }

    /// The window's page is gone. What the user asked for stays.
    pub(super) fn detach_monitor(&self, window: &str) {
        if let Some(monitor) = self.monitors().get_mut(window) {
            monitor.page_gaps += u64::from(monitor.token.is_some());
            self.write_calls(monitor.detach());
        }
    }

    pub(super) fn monitor_wanted(&self, window: &str) -> bool {
        self.monitors().get(window).is_some_and(Monitor::wanted)
    }

    /// Note why the page could not even be asked. One that has no token does
    /// not record, and only the next start or page will change that.
    pub(super) fn monitor_problem(&self, window: &str, problem: &WorkflowError) {
        if let Some(monitor) = self.monitors().get_mut(window)
            && monitor.wanted()
        {
            if monitor.token.is_none() {
                monitor.applied = Some(false);
            }
            monitor.problem = Some(problem.clone());
        }
    }

    /// The windows whose calls should be logged, and whether they are.
    pub(crate) fn monitor_reports(&self) -> Vec<Value> {
        let monitors = self.monitors();
        let mut wanted: Vec<_> = monitors.iter().filter(|(_, m)| m.desired).collect();
        wanted.sort_by_key(|(window, _)| *window);
        wanted
            .into_iter()
            .map(|(window, monitor)| monitor.report(window))
            .collect()
    }
}

#[cfg(test)]
#[path = "monitor_tests.rs"]
mod tests;
