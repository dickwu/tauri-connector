//! Console, runtime and file logs, plus the marks that scope them.

use super::*;
use crate::state::{LogEntry, LogSource, LogTail};

const LEVELS: [&str; 5] = ["error", "warn", "info", "log", "debug"];
const RUNTIME_KINDS: [&str; 5] = [
    "window_error",
    "unhandledrejection",
    "network",
    "navigation",
    "resource_error",
];

fn invalid_arguments(id: &str, message: impl Into<String>) -> Response {
    Response::not_dispatched(id.to_string(), "invalid_arguments", message)
}

/// Take the console entries the page has not sent yet; it sends them every few
/// seconds. After an error it still has them, if any, and may send them later.
async fn take_page_logs(window_id: &str, bridge: &Bridge) -> Result<Vec<LogEntry>, BridgeError> {
    const TIMEOUT_MS: u64 = 1_500;
    // A page that is busy until then keeps its entries, because the answer
    // might arrive when nobody waits for it any more.
    let deadline = now_ms() + TIMEOUT_MS - 250;
    let script = format!(
        "(function(){{return typeof window.__CONNECTOR_TAKE_LOGS__==='function'?window.__CONNECTOR_TAKE_LOGS__({deadline}):[]}})()"
    );
    let value = bridge
        .execute_js_for_window_typed(&script, TIMEOUT_MS, window_id)
        .await?;
    let entries = pending_log_entries(&value, window_id);
    if entries.is_empty() && now_ms() > deadline {
        return Err(BridgeError::NotDispatched {
            request_id: String::new(),
            reason: "it was busy".into(),
        });
    }
    Ok(entries)
}

fn pending_log_entries(value: &serde_json::Value, window_id: &str) -> Vec<LogEntry> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            Some(LogEntry {
                level: item.get("level")?.as_str()?.to_string(),
                message: item.get("message")?.as_str()?.to_string(),
                timestamp: item.get("timestamp").and_then(|t| t.as_u64()).unwrap_or(0),
                window_id: item
                    .get("windowId")
                    .and_then(|w| w.as_str())
                    .unwrap_or(window_id)
                    .to_string(),
            })
        })
        .collect()
}

/// The filters log reads share. Each one compares a field of the entry itself:
/// payloads and arguments hold fields of the same names. A log whose entries
/// lack the field is not filtered by it.
#[derive(Default)]
pub(super) struct LogFilter {
    pub(super) since: Option<u64>,
    pub(super) levels: Option<Vec<String>>,
    pub(super) window_id: Option<String>,
    pub(super) kinds: Option<Vec<String>>,
    /// Matched against the whole line. Overrides `text`.
    pub(super) pattern: Option<Regex>,
    /// Lower-case text to find anywhere in the line.
    pub(super) text: Option<String>,
}

impl LogFilter {
    /// Check the arguments; the error says which one is wrong.
    pub(super) async fn new(
        state: &PluginState,
        since: Option<u64>,
        since_mark: Option<&str>,
        level: Option<&str>,
        pattern: Option<&str>,
    ) -> Result<Self, String> {
        Ok(Self {
            since: resolve_since_mark(state, since, since_mark).await?,
            levels: names("level", level, &LEVELS)?,
            pattern: pattern
                .map(|pattern| Regex::new(pattern).map_err(|e| format!("Invalid regex: {e}")))
                .transpose()?,
            ..Self::default()
        })
    }

    /// The entry on this line, if it passes.
    pub(super) fn keep(&self, line: &str) -> Option<serde_json::Value> {
        let matches = match (&self.pattern, &self.text) {
            (Some(pattern), _) => pattern.is_match(line),
            (None, Some(text)) => line.to_lowercase().contains(text),
            (None, None) => true,
        };
        // Parsing takes longest, so only for lines that match.
        if !matches {
            return None;
        }
        let entry: serde_json::Value = serde_json::from_str(line).ok()?;
        let named = |field: &str, wanted: &Option<Vec<String>>| {
            let (Some(name), Some(wanted)) = (entry[field].as_str(), wanted) else {
                return true;
            };
            wanted.iter().any(|wanted| wanted == name)
        };
        let recent = self.since.is_none_or(|since| {
            entry["timestamp"]
                .as_u64()
                .is_none_or(|timestamp| timestamp >= since)
        });
        let in_window = self
            .window_id
            .as_deref()
            .is_none_or(|wanted| entry["window_id"].as_str().is_none_or(|id| id == wanted));
        (recent && in_window && named("level", &self.levels) && named("kind", &self.kinds))
            .then_some(entry)
    }
}

/// Names in a comma-separated argument. An unknown one is an error: it would
/// match nothing and look like an empty log.
fn names(what: &str, list: Option<&str>, known: &[&str]) -> Result<Option<Vec<String>>, String> {
    let Some(list) = list else {
        return Ok(None);
    };
    let names: Vec<String> = list
        .split(',')
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    match names.iter().find(|name| !known.contains(&name.as_str())) {
        Some(name) => Err(format!("Unknown {what}: {name}. Use: {}", known.join(", "))),
        None => Ok((!names.is_empty()).then_some(names)),
    }
}

fn warn(result: &mut serde_json::Value, warning: serde_json::Value) {
    match result["warnings"].as_array_mut() {
        Some(warnings) => warnings.push(warning),
        None => result["warnings"] = serde_json::json!([warning]),
    }
}

/// The answer to every log read: the entries under `key`, oldest first, and
/// whether any are missing.
pub(super) fn tail_result<T: serde::Serialize>(key: &str, tail: LogTail<T>) -> serde_json::Value {
    let mut result = serde_json::json!({
        "count": tail.entries.len(),
        "truncated": tail.truncated,
        key: tail.entries,
    });
    if tail.dropped {
        result["olderDropped"] = true.into();
    }
    if let Some((count, reason)) = tail.lost {
        let warning = serde_json::json!({
            "code": "entries_lost",
            "count": count,
            "message": format!("Up to {count} entries of this log are missing, because they could not be written: {reason}"),
        });
        warn(&mut result, warning);
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub async fn console_logs(
    id: &str,
    lines: usize,
    filter: Option<&str>,
    pattern: Option<&str>,
    level: Option<&str>,
    since_mark: Option<&str>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let query = match LogFilter::new(state, None, since_mark, level, pattern).await {
        Ok(query) => LogFilter {
            text: filter.map(str::to_lowercase),
            window_id: Some(window_id.to_string()),
            ..query
        },
        Err(message) => return invalid_arguments(id, message),
    };
    read_console(id, lines, query, window_id, bridge, state).await
}

/// Console entries of a window, with those its page has not sent yet.
pub(super) async fn read_console(
    id: &str,
    lines: usize,
    filter: LogFilter,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let kept_back = match take_page_logs(window_id, bridge).await {
        Ok(entries) => {
            state.push_logs(entries).await;
            None
        }
        Err(error) => bridge_error_outcome(error).error,
    };
    let tail = state
        .read_log(LogSource::Console, lines, move |line| filter.keep(line))
        .await;
    let mut result = tail_result("logs", tail);
    if let Some(error) = kept_back {
        let warning = serde_json::json!({
            "code": "page_not_drained",
            "windows": [window_id],
            "message": format!("The newest entries may be missing, because the page did not hand over those it has not sent yet: {}", error.message),
        });
        warn(&mut result, warning);
    }
    Response::success(id.to_string(), result)
}

// ============ Log Management ============

pub async fn clear_logs(id: &str, source: &str, bridge: &Bridge, state: &PluginState) -> Response {
    let sources = match LogSource::parse(source) {
        Some(source) => vec![source],
        None if source == "all" => LogSource::ALL.to_vec(),
        None => {
            return invalid_arguments(
                id,
                format!("Unknown source: {source}. Use: console, ipc, events, runtime, all"),
            );
        }
    };

    // Entries a page still holds would arrive after the clear and look new.
    let mut unreachable = Vec::new();
    if sources.contains(&LogSource::Console) {
        let windows = bridge.window_labels().await;
        let taken = futures_util::future::join_all(
            windows.iter().map(|window| take_page_logs(window, bridge)),
        )
        .await;
        for (window, taken) in windows.into_iter().zip(taken) {
            let Err(error) = taken else { continue };
            let error = bridge_error_outcome(error).error;
            // A page without the connector script holds no entries.
            if error.is_none_or(|error| error.code != "origin_not_injected") {
                unreachable.push(window);
            }
        }
    }

    state.capture.flush_logs().await;
    let mut failures = Vec::new();
    for source in sources {
        if let Err(e) = state.clear_log(source).await {
            failures.push(format!("{}: {e}", source.name()));
        }
    }
    if !failures.is_empty() {
        let message = format!("Could not clear these logs: {}", failures.join("; "));
        let error = WorkflowError::new("execution_failed", "executing", message);
        // The other logs are empty now.
        let outcome = ExecutionOutcome::failed(error, EffectStatus::Possible);
        return Response::outcome_error(id.to_string(), outcome);
    }

    let mut result = serde_json::json!({ "cleared": true, "source": source });
    if !unreachable.is_empty() {
        result["warnings"] = serde_json::json!([{
            "code": "page_not_drained",
            "windows": unreachable,
            "message": "These windows did not answer. Console entries their pages logged just before the clear may still arrive",
        }]);
    }
    Response::success(id.to_string(), result)
}

#[allow(clippy::too_many_arguments)]
pub async fn read_log_file(
    id: &str,
    source: &str,
    lines: usize,
    level: Option<&str>,
    pattern: Option<&str>,
    since: Option<u64>,
    since_mark: Option<&str>,
    previous: bool,
    window_id: Option<&str>,
    state: &PluginState,
) -> Response {
    let Some(log) = LogSource::parse(source) else {
        return invalid_arguments(
            id,
            format!("Unknown source: {source}. Use: console, ipc, events, runtime"),
        );
    };
    if previous && since_mark.is_some() {
        return invalid_arguments(
            id,
            "Marks are set in this run, so none of the previous run's entries come after one. Use since (epoch ms) with previous",
        );
    }
    let filter = match LogFilter::new(state, since, since_mark, level, pattern).await {
        Ok(filter) => LogFilter {
            window_id: window_id.map(str::to_string),
            ..filter
        },
        Err(message) => return invalid_arguments(id, message),
    };
    let keep = move |line: &str| filter.keep(line);

    let mut result = if previous {
        match state.read_previous_log(log, lines, keep).await {
            Some((file, tail)) => {
                let mut result = tail_result("entries", tail);
                result["file"] = file.to_string_lossy().into();
                result
            }
            None => {
                let mut result = tail_result("entries", LogTail::<serde_json::Value>::default());
                result["note"] = "No finished run of this executable left any logs. Runs of another one, such as the app built in another worktree, do not count".into();
                result
            }
        }
    } else {
        state.capture.flush_logs().await;
        tail_result("entries", state.read_log(log, lines, keep).await)
    };
    result["source"] = source.into();
    result["previous"] = previous.into();
    Response::success(id.to_string(), result)
}

#[allow(clippy::too_many_arguments)]
pub async fn runtime_get_captured(
    id: &str,
    kind: Option<&str>,
    level: Option<&str>,
    pattern: Option<&str>,
    since: Option<u64>,
    since_mark: Option<&str>,
    limit: usize,
    window_id: Option<&str>,
    state: &PluginState,
) -> Response {
    let filter = match (
        LogFilter::new(state, since, since_mark, level, pattern).await,
        names("kind", kind, &RUNTIME_KINDS),
    ) {
        (Ok(filter), Ok(kinds)) => LogFilter {
            kinds,
            window_id: window_id.map(str::to_string),
            ..filter
        },
        (Err(message), _) | (_, Err(message)) => return invalid_arguments(id, message),
    };
    read_runtime(id, limit, filter, state).await
}

pub(super) async fn read_runtime(
    id: &str,
    limit: usize,
    filter: LogFilter,
    state: &PluginState,
) -> Response {
    let tail = state
        .read_log(LogSource::Runtime, limit, move |line| filter.keep(line))
        .await;
    Response::success(id.to_string(), tail_result("entries", tail))
}

pub async fn debug_mark(id: &str, label: Option<&str>, state: &PluginState) -> Response {
    let timestamp_ms = now_ms();
    let mark_id = format!(
        "mark_{}_{}",
        timestamp_ms,
        label
            .map(crate::artifacts::slug)
            .unwrap_or_else(|| "debug".to_string())
    );
    state
        .debug_marks
        .lock()
        .await
        .insert(mark_id.clone(), timestamp_ms);
    Response::success(
        id.to_string(),
        serde_json::json!({
            "markId": mark_id,
            "label": label,
            "timestampMs": timestamp_ms
        }),
    )
}

/// The time an entry must reach to pass both `since` and the mark. The error
/// for an unknown mark names the known ones.
pub(super) async fn resolve_since_mark(
    state: &PluginState,
    since: Option<u64>,
    since_mark: Option<&str>,
) -> Result<Option<u64>, String> {
    const NAMED: usize = 10;
    let Some(mark) = since_mark else {
        return Ok(since);
    };
    let marks = state.debug_marks.lock().await;
    if let Some(timestamp) = marks.get(mark) {
        return Ok(since.max(Some(*timestamp)));
    }
    let mut known: Vec<(u64, &str)> = marks.iter().map(|(id, at)| (*at, id.as_str())).collect();
    known.sort_unstable_by(|a, b| b.cmp(a));
    let named: Vec<&str> = known.iter().take(NAMED).map(|(_, id)| *id).collect();
    let known = match known.len() {
        0 => "No mark has been set since the app started".to_string(),
        count if count > NAMED => format!(
            "Newest marks: {} ({} older ones)",
            named.join(", "),
            count - NAMED
        ),
        _ => format!("Known marks, newest first: {}", named.join(", ")),
    };
    Err(format!(
        "Unknown mark: {mark}. {known}. Marks are lost when the app restarts; use since (epoch ms) instead"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{IpcEvent, RuntimeEntry};
    use connector_client::outcome::ExecutionStatus;
    use serde_json::{Value, json};
    use std::path::PathBuf;

    fn test_state() -> (PluginState, PathBuf) {
        let dir = std::env::temp_dir().join(format!("connector-logs-{}", uuid::Uuid::new_v4()));
        (PluginState::new(dir.clone()).unwrap(), dir)
    }

    fn log(level: &str, message: &str, timestamp: u64) -> LogEntry {
        LogEntry {
            level: level.into(),
            message: message.into(),
            timestamp,
            window_id: "main".into(),
        }
    }

    fn runtime(kind: &str, level: &str, data: Value) -> RuntimeEntry {
        RuntimeEntry {
            kind: kind.into(),
            level: level.into(),
            message: String::new(),
            timestamp: 1,
            window_id: "main".into(),
            data,
        }
    }

    fn ok(response: Response) -> Value {
        match response.payload {
            ResponsePayload::Success { result } => result,
            ResponsePayload::Error { error } => panic!("{error}"),
        }
    }

    /// The message of a response that refused its arguments.
    fn refused(response: Response) -> String {
        let outcome = response.outcome.expect("typed outcome");
        assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
        let error = outcome.error.unwrap();
        assert_eq!(error.code, "invalid_arguments");
        error.message
    }

    /// A bridge whose `main` page hands over `buffered` once, as the real page
    /// does, and has nothing more after that.
    async fn page_holding(buffered: Value) -> Bridge {
        let (bridge, mut commands) = crate::bridge::test_queued_bridge().await;
        let page = bridge.clone();
        tokio::spawn(async move {
            let mut buffered = Some(buffered);
            while let Some(command) = commands.recv().await {
                let command: Value = serde_json::from_str(&command).unwrap();
                let taken = buffered.take().unwrap_or_else(|| json!([]));
                crate::bridge::test_page_message(
                    &page,
                    json!({"id": command["id"], "result": taken}),
                )
                .await;
            }
        });
        bridge
    }

    async fn console(state: &PluginState, bridge: &Bridge, since_mark: Option<&str>) -> Response {
        console_logs("l", 50, None, None, None, since_mark, "main", bridge, state).await
    }

    async fn file(state: &PluginState, source: &str, since: Option<u64>) -> Response {
        read_log_file("f", source, 50, None, None, since, None, false, None, state).await
    }

    #[test]
    fn flushed_page_logs_become_log_entries() {
        let page = json!([
            {"level": "log", "message": "saved", "timestamp": 1700000000000u64, "windowId": "main"},
            {"level": "warn", "message": "no window id", "timestamp": 1},
            {"message": "missing level"},
        ]);
        let entries = super::pending_log_entries(&page, "editor");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].message, "saved");
        assert_eq!(entries[0].window_id, "main");
        assert_eq!(entries[1].window_id, "editor");
        assert!(super::pending_log_entries(&json!(null), "main").is_empty());
    }

    #[tokio::test]
    async fn filters_compare_the_entrys_own_fields_not_its_payload() {
        let (state, dir) = test_state();
        for (timestamp, in_args) in [(2_000, 1), (500, 9_000)] {
            state
                .push_ipc_event(IpcEvent {
                    command: "save".into(),
                    args: json!({ "timestamp": in_args }),
                    timestamp,
                    duration_ms: None,
                    error: None,
                })
                .await;
        }
        let kept = ok(file(&state, "ipc", Some(1_000)).await);
        assert_eq!(kept["count"], 1, "{kept}");
        assert_eq!(kept["entries"][0]["timestamp"], 2_000);

        state
            .push_runtime(runtime(
                "navigation",
                "info",
                json!({"level": "error", "kind": "network", "window_id": "other"}),
            ))
            .await;
        for (kind, level, window, count) in [
            (None, Some("error"), None, 0),
            (Some("network"), None, None, 0),
            (None, None, Some("other"), 0),
            (Some("navigation"), Some("error, info"), Some("main"), 1),
        ] {
            let read =
                runtime_get_captured("r", kind, level, None, None, None, 10, window, &state).await;
            assert_eq!(ok(read)["count"], count, "{kind:?} {level:?} {window:?}");
        }
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_mark_scopes_console_file_and_runtime_reads() {
        let (state, dir) = test_state();
        let bridge = page_holding(json!([])).await;
        let mark = ok(debug_mark("m", Some("before save"), &state).await);
        let (id, at) = (
            mark["markId"].as_str().unwrap(),
            mark["timestampMs"].as_u64().unwrap(),
        );
        state
            .push_logs(vec![log("log", "before", at - 1), log("log", "after", at)])
            .await;
        let read = ok(console(&state, &bridge, Some(id)).await);
        assert_eq!(read["count"], 1, "{read}");
        assert_eq!(read["logs"][0]["message"], "after");
        for (since, count) in [(None, 1), (Some(at + 1), 0), (Some(0), 1)] {
            let read = read_log_file(
                "f",
                "console",
                50,
                None,
                None,
                since,
                Some(id),
                false,
                None,
                &state,
            )
            .await;
            assert_eq!(ok(read)["count"], count, "both limits apply: {since:?}");
        }

        for response in [
            console(&state, &bridge, Some("mark_1_typo")).await,
            read_log_file(
                "f",
                "ipc",
                50,
                None,
                None,
                Some(at),
                Some("mark_1_typo"),
                false,
                None,
                &state,
            )
            .await,
            runtime_get_captured(
                "r",
                None,
                None,
                None,
                None,
                Some("mark_1_typo"),
                10,
                None,
                &state,
            )
            .await,
        ] {
            let message = refused(response);
            assert!(message.contains("mark_1_typo"), "{message}");
            assert!(message.contains(id), "names the known marks: {message}");
        }
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_unknown_mark_lists_only_the_newest_ones() {
        let (state, dir) = test_state();
        let message = resolve_since_mark(&state, None, Some("x"))
            .await
            .unwrap_err();
        assert!(message.contains("No mark has been set"), "{message}");
        for at in 0..13 {
            state.debug_marks.lock().await.insert(format!("m{at}"), at);
        }
        let message = resolve_since_mark(&state, None, Some("x"))
            .await
            .unwrap_err();
        assert!(message.contains("m12, m11,"), "{message}");
        assert!(message.contains("m3 (3 older ones)"), "{message}");
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn bad_arguments_are_refused_and_change_nothing() {
        let (state, dir) = test_state();
        let bridge = page_holding(json!([])).await;
        state.push_logs(vec![log("warn", "kept", 1)]).await;
        let message = refused(clear_logs("c", "consol", &bridge, &state).await);
        assert!(message.contains("console, ipc, events, runtime, all"));
        let message = refused(file(&state, "all", None).await);
        assert!(message.contains("console, ipc, events, runtime"));
        for (level, pattern, reason) in [
            (Some("warning"), None, "Unknown level: warning"),
            (None, Some("("), "Invalid regex"),
        ] {
            let message = refused(
                console_logs("l", 50, None, pattern, level, None, "main", &bridge, &state).await,
            );
            assert!(message.contains(reason), "{message}");
        }
        let message = refused(
            runtime_get_captured("r", Some("error"), None, None, None, None, 10, None, &state)
                .await,
        );
        assert!(message.contains("Unknown kind: error"), "{message}");
        assert_eq!(ok(file(&state, "console", None).await)["count"], 1);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_kind_and_level_the_page_records_can_be_asked_for() {
        let page = include_str!("../bridge/page.js");
        let calls = Regex::new(r"captureRuntime\('(\w+)', '(\w+)'").unwrap();
        let mut seen = 0;
        for call in calls.captures_iter(page) {
            assert!(RUNTIME_KINDS.contains(&&call[1]), "{}", &call[0]);
            assert!(LEVELS.contains(&&call[2]), "{}", &call[0]);
            seen += 1;
        }
        assert!(seen > 0, "the page records runtime entries");
    }

    #[tokio::test]
    async fn a_read_says_when_older_matches_were_left_out() {
        let (state, dir) = test_state();
        for n in 0..3 {
            state.push_logs(vec![log("log", &n.to_string(), n)]).await;
        }
        for (lines, truncated) in [(2, true), (3, false)] {
            let read = read_log_file(
                "f", "console", lines, None, None, None, None, false, None, &state,
            )
            .await;
            let read = ok(read);
            assert_eq!(read["count"], lines);
            assert_eq!(read["truncated"], truncated);
            assert_eq!(read["entries"][lines - 1]["message"], "2", "newest last");
            assert!(read.get("olderDropped").is_none());
        }
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn clearing_also_drops_what_the_page_has_not_sent_yet() {
        let (state, dir) = test_state();
        let bridge = page_holding(json!([
            {"level": "error", "message": "old failure", "timestamp": 1, "windowId": "main"}
        ]))
        .await;
        state
            .push_logs(vec![log("error", "older failure", 1)])
            .await;
        let cleared = ok(clear_logs("c", "console", &bridge, &state).await);
        assert_eq!(cleared, json!({"cleared": true, "source": "console"}));
        let read = ok(console(&state, &bridge, None).await);
        assert_eq!(read["logs"], json!([]));
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_event_received_before_a_clear_does_not_appear_after_it() {
        use tauri::Emitter;
        let (state, dir) = test_state();
        let bridge = page_holding(json!([])).await;
        let app = tauri::test::mock_app();
        state
            .capture
            .listen(app.handle(), &["saved".into()], None, &state)
            .unwrap();
        // The listener writes in the background, so one round proves little.
        for round in 0..100 {
            app.emit("saved", round).unwrap();
            let read = ok(file(&state, "events", None).await);
            assert_eq!(read["entries"][0]["payload"], round, "{read}");
            app.emit("saved", round).unwrap();
            ok(clear_logs("c", "events", &bridge, &state).await);
            let read = ok(file(&state, "events", None).await);
            assert_eq!(read["count"], 0, "round {round}: {read}");
        }
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_unreachable_page_does_not_keep_logs_from_being_cleared() {
        let (state, dir) = test_state();
        let (bridge, commands) = crate::bridge::test_queued_bridge().await;
        drop(commands);
        state.push_logs(vec![log("error", "old", 1)]).await;
        let cleared = ok(clear_logs("c", "all", &bridge, &state).await);
        assert_eq!(cleared["cleared"], true);
        let read = ok(console(&state, &bridge, None).await);
        assert_eq!(read["count"], 0);
        for answer in [&cleared, &read] {
            let warning = &answer["warnings"][0];
            assert_eq!(warning["code"], "page_not_drained");
            assert_eq!(warning["windows"], json!(["main"]));
        }
        let message = read["warnings"][0]["message"].as_str().unwrap();
        assert!(!message.ends_with(": "), "says why: {message}");
        // The runtime log has no page buffer, so no page is asked.
        let cleared = ok(clear_logs("c", "runtime", &bridge, &state).await);
        assert!(cleared.get("warnings").is_none(), "{cleared}");
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn entries_of_a_busy_page_are_not_lost_in_an_answer_that_comes_late() {
        // The page gets to the first request `late` milliseconds after the
        // deadline in it.
        let read_until_it_arrives = async |late: i64| {
            let (state, dir) = test_state();
            let (bridge, mut commands) = crate::bridge::test_queued_bridge().await;
            let page = bridge.clone();
            tokio::spawn(async move {
                let given = Regex::new(r"__CONNECTOR_TAKE_LOGS__\((\d+)\)").unwrap();
                let mut holds = json!([{"level": "error", "message": "failed", "timestamp": 1}]);
                let mut busy = true;
                while let Some(command) = commands.recv().await {
                    let command: Value = serde_json::from_str(&command).unwrap();
                    let deadline: Option<u64> = given
                        .captures(command["script"].as_str().unwrap())
                        .map(|found| found[1].parse().unwrap());
                    if std::mem::take(&mut busy) {
                        let until = deadline.unwrap_or(now_ms() + 1_250);
                        let wait = until.saturating_add_signed(late).saturating_sub(now_ms());
                        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    }
                    let taken = if deadline.is_some_and(|deadline| now_ms() > deadline) {
                        json!([])
                    } else {
                        holds.take()
                    };
                    let answer = json!({"id": command["id"], "result": taken});
                    crate::bridge::test_page_message(&page, answer).await;
                }
            });
            for attempt in 1.. {
                let read = ok(console(&state, &bridge, None).await);
                let warned = read["warnings"][0]["code"] == "page_not_drained";
                assert_ne!(warned, read["count"] == 1, "{late}: {read}");
                if !warned {
                    break;
                }
                assert!(attempt < 10, "the page never hands it over");
            }
            drop(state);
            std::fs::remove_dir_all(dir).unwrap();
        };
        tokio::join!(
            read_until_it_arrives(-100),
            read_until_it_arrives(1),
            read_until_it_arrives(400)
        );
    }

    #[test]
    fn a_read_says_how_many_entries_could_not_be_written() {
        let tail = LogTail::<Value> {
            lost: Some((3, "No space left on device".into())),
            ..Default::default()
        };
        let mut result = tail_result("logs", tail);
        assert_eq!(result["warnings"][0]["code"], "entries_lost");
        assert_eq!(result["warnings"][0]["count"], 3);
        let message = result["warnings"][0]["message"].as_str().unwrap();
        assert!(message.contains("No space left on device"), "{message}");
        warn(&mut result, json!({"code": "page_not_drained"}));
        assert_eq!(result["warnings"].as_array().unwrap().len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_clear_is_an_error_but_the_other_logs_are_cleared() {
        let (state, dir) = test_state();
        let bridge = Bridge::start().unwrap();
        state.push_logs(vec![log("error", "old failure", 1)]).await;
        state
            .push_runtime(runtime("network", "error", Value::Null))
            .await;
        std::fs::remove_file(dir.join("ipc.log")).unwrap();
        std::fs::create_dir(dir.join("ipc.log")).unwrap();
        let response = clear_logs("c", "all", &bridge, &state).await;
        let outcome = response.into_outcome("clear_logs");
        let error = outcome
            .error
            .expect("a log that was not cleared must not be reported as cleared")
            .message;
        assert!(error.contains("ipc: "), "{error}");
        assert!(!error.contains("console"), "{error}");
        for source in ["console", "runtime"] {
            let read = ok(file(&state, source, None).await);
            assert_eq!(read["count"], 0, "{source}: {read}");
        }
        assert_eq!(outcome.execution, ExecutionStatus::Failed);
        assert_eq!(outcome.effect, EffectStatus::Possible);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_previous_run_is_read_on_request() {
        let dir = std::env::temp_dir().join(format!("connector-logs-{}", uuid::Uuid::new_v4()));
        let previous = async |state: &PluginState, since_mark| {
            read_log_file(
                "f",
                "console",
                50,
                Some("error"),
                None,
                None,
                since_mark,
                true,
                None,
                state,
            )
            .await
        };
        let first = PluginState::new(dir.clone()).unwrap();
        let none = ok(previous(&first, None).await);
        assert_eq!(none["entries"], json!([]));
        assert!(none["note"].is_string(), "{none}");
        first
            .push_logs(vec![log("error", "crashed here", 1), log("log", "x", 2)])
            .await;
        first.stop();

        let second = PluginState::new(dir.clone()).unwrap();
        second.push_logs(vec![log("error", "this run", 3)]).await;
        let read = ok(previous(&second, None).await);
        assert_eq!(read["count"], 1, "{read}");
        assert_eq!(read["entries"][0]["message"], "crashed here");
        assert_eq!(read["previous"], true);
        assert_eq!(
            read["file"],
            dir.join("console.prev.log").to_string_lossy().as_ref()
        );
        let current = ok(file(&second, "console", None).await);
        assert_eq!(current["entries"][0]["message"], "this run");
        assert_eq!(current["previous"], false);
        let message = refused(previous(&second, Some("mark_1_debug")).await);
        assert!(message.contains("previous run"), "{message}");
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
