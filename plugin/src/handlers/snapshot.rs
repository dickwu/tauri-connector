//! DOM reads: snapshots, the DOM cache, element lookup, styles and search.

use super::*;
use crate::state::RefTurn;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FIND_JS: &str = include_str!("../../js/find.js");

const TIME_BUDGET_MS: u64 = 1_000;
const MAX_TIME_BUDGET_MS: u64 = 10_000;
/// Time a snapshot may take besides its walk, for rendering and sending rows.
const SNAPSHOT_MARGIN_MS: u64 = 14_000;
/// Time for the snapshots that search and the DOM cache take themselves.
const OWN_SNAPSHOT_MS: u64 = TIME_BUDGET_MS + SNAPSHOT_MARGIN_MS;
/// A search is only as good as the rows it sees, so its walk may take longer.
const SEARCH_BUDGET_MS: u64 = 5_000;

/// Most bytes of matches a search returns, and of one long row in them.
const MAX_MATCH_BYTES: usize = 20_000;
const MAX_ROW_BYTES: usize = 600;

/// How much of the page's text and HTML is read at most, in UTF-16 units.
const PAGE_TEXT_LIMIT: usize = 200_000;
const PAGE_HTML_LIMIT: usize = 500_000;
const DEFAULT_MAX_CHARS: usize = 20_000;

/// Time for finding elements.
const FIND_MS: u64 = 10_000;
const DEFAULT_FOUND: usize = 20;
const MAX_FOUND: usize = 1_000;

fn mode_error(mode: &str) -> Option<String> {
    (!matches!(mode, "ai" | "accessibility" | "structure")).then(|| {
        format!("Unknown snapshot mode '{mode}' (expected ai, accessibility or structure)")
    })
}

fn invalid_arguments(id: &str, message: impl Into<String>) -> Response {
    Response::not_dispatched(id.to_string(), "invalid_arguments", message)
}

/// Options of the page's `__CONNECTOR_SNAPSHOT__`, where 0 means no limit.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PageOptions<'a> {
    mode: &'a str,
    selector: Option<&'a str>,
    max_depth: u64,
    max_elements: u64,
    max_tokens: u64,
    react_enrich: bool,
    follow_portals: bool,
    shadow_dom: bool,
    time_budget_ms: u64,
    ref_start: usize,
    /// Write each ref into the DOM as `data-connector-ref`.
    stamp_refs: bool,
}

impl<'a> PageOptions<'a> {
    /// The whole page with every row inline, for a read that must not leave marks
    /// in the page: the caller did not ask for a snapshot.
    fn whole_page(mode: &'a str, ref_start: usize, time_budget_ms: u64) -> Self {
        Self {
            mode,
            selector: None,
            max_depth: 0,
            max_elements: 0,
            max_tokens: 0,
            react_enrich: true,
            follow_portals: true,
            shadow_dom: false,
            time_budget_ms,
            ref_start,
            stamp_refs: false,
        }
    }

    /// Whether the text shows the page the way a search would read it.
    fn is_default_form(&self) -> bool {
        self.selector.is_none()
            && self.max_depth == 0
            && self.react_enrich
            && self.follow_portals
            && !self.shadow_dom
    }

    /// The expression that takes the snapshot. Exceptions reach the host as
    /// text only, so the ones a selector causes are returned with their code.
    fn script(&self) -> String {
        let options = json!(self);
        format!(
            r#"(() => {{
            try {{ return window.__CONNECTOR_SNAPSHOT__({options}); }}
            catch (error) {{
                const code = error?.code === 'target_not_found' ? error.code
                    : error?.name === 'SyntaxError' ? 'invalid_arguments' : null;
                if (!code) throw error;
                return {{ code, error: String(error.message), dispatched: false }};
            }}
        }})()"#
        )
    }
}

/// A snapshot as the page returns it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageSnapshot {
    snapshot: String,
    /// Refs of the inline rows.
    #[serde(default)]
    refs: Value,
    /// Every ref, when some rows are not inline; else null.
    #[serde(default)]
    all_refs: Value,
    #[serde(default)]
    subtrees: Vec<Subtree>,
    #[serde(default)]
    meta: Map<String, Value>,
    #[serde(default)]
    text_content: String,
    #[serde(default)]
    html: String,
}

/// Rows a token budget kept out of the inline text.
#[derive(Deserialize)]
struct Subtree {
    label: String,
    content: String,
}

impl PageSnapshot {
    fn ref_table(&self) -> &Value {
        if self.all_refs.is_null() {
            &self.refs
        } else {
            &self.all_refs
        }
    }

    /// Move out what the cache keeps of a page read `at`, which is `timestamp`
    /// in milliseconds. `refs`, `all_refs` and `meta` stay for the reply.
    fn take_entry(&mut self, options: &PageOptions, at: Instant, timestamp: u64) -> DomEntry {
        let meta = SnapshotMeta::deserialize(&self.meta).unwrap_or_default();
        DomEntry {
            snapshot: std::mem::take(&mut self.snapshot),
            snapshot_mode: options.mode.to_string(),
            subtrees: self.subtrees.drain(..).map(|tree| tree.content).collect(),
            snapshot_refs: RefMap::deserialize(self.ref_table()).unwrap_or_default(),
            whole_page_at: (options.is_default_form() && !meta.truncated).then_some(at),
            meta,
            timestamp,
            ..Default::default()
        }
    }
}

fn deadline_in(ms: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_millis(ms)
}

fn ms_until(deadline: tokio::time::Instant) -> u64 {
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    left.as_millis() as u64
}

/// Wait for this read's turn to number refs, but not past its deadline. Reads
/// of a page that hangs would otherwise fail one after the other, each after its
/// full time.
async fn ref_turn(
    id: &str,
    deadline: tokio::time::Instant,
    window_id: &str,
    state: &PluginState,
) -> Result<RefTurn, Box<Response>> {
    let turn = tokio::time::timeout_at(deadline, state.number_refs(window_id)).await;
    turn.map_err(|_| {
        let message = format!(
            "Not started: another read of window '{window_id}' is still waiting for its page"
        );
        let busy = Response::not_dispatched(id.to_string(), "resource_busy", message);
        Box::new(busy)
    })
}

/// Run a script built from [`PageOptions::script`].
async fn page_snapshot(
    id: &str,
    what: &str,
    script: &str,
    deadline: tokio::time::Instant,
    window_id: &str,
    bridge: &Bridge,
) -> Result<PageSnapshot, Box<Response>> {
    let unread = |e| Box::new(read_only_error_response(id, what, e));
    bridge
        .refuse_if_hidden(window_id, id)
        .await
        .map_err(unread)?;
    let result = bridge
        .execute_js_for_window_typed(script, ms_until(deadline), window_id)
        .await
        .map_err(unread)?;
    if let Some(outcome) = page_failure(&result) {
        return Err(Box::new(Response::outcome_error(id.to_string(), outcome)));
    }
    serde_json::from_value(result).map_err(|e| {
        let message = format!("{what} failed: the page sent no usable snapshot: {e}");
        Box::new(Response::error(id.to_string(), message))
    })
}

/// JS statement declaring the computed-style property filter.
fn styles_filter_js(properties: Option<&[String]>) -> String {
    match properties {
        Some(props) => {
            let list: Vec<String> = props.iter().map(|p| js_string(p)).collect();
            format!("const filter = [{}];", list.join(","))
        }
        None => "const filter = null;".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn dom_snapshot(
    id: &str,
    mode: &str,
    selector: Option<&str>,
    max_depth: Option<u64>,
    max_elements: Option<u64>,
    max_tokens: Option<u64>,
    react_enrich: bool,
    follow_portals: bool,
    shadow_dom: bool,
    include_refs: bool,
    time_budget_ms: Option<u64>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    if let Some(message) = mode_error(mode) {
        return invalid_arguments(id, message);
    }
    let time_budget_ms = time_budget_ms.unwrap_or(TIME_BUDGET_MS);
    if !(1..=MAX_TIME_BUDGET_MS).contains(&time_budget_ms) {
        let message = format!("time_budget_ms must be from 1 to {MAX_TIME_BUDGET_MS}");
        return invalid_arguments(id, message);
    }
    let selector = selector.filter(|selector| !selector.is_empty());

    let deadline = deadline_in(time_budget_ms + SNAPSHOT_MARGIN_MS);
    let turn = match ref_turn(id, deadline, window_id, state).await {
        Ok(turn) => turn,
        Err(response) => return *response,
    };
    let (at, timestamp) = (Instant::now(), now_ms());
    let options = PageOptions {
        mode,
        selector,
        max_depth: max_depth.unwrap_or(0),
        max_elements: max_elements.unwrap_or(0),
        max_tokens: max_tokens.unwrap_or(0),
        react_enrich,
        follow_portals,
        shadow_dom,
        time_budget_ms,
        ref_start: turn.ref_start(),
        stamp_refs: true,
    };
    let script = options.script();
    let mut page =
        match page_snapshot(id, "DOM snapshot", &script, deadline, window_id, bridge).await {
            Ok(page) => page,
            Err(response) => return *response,
        };

    let mut files = None;
    if !page.subtrees.is_empty() {
        let dir = state.log_dir.join("snapshots");
        let lock = state.snapshot_prune_lock.clone();
        let window = window_id.to_string();
        let written = tokio::task::spawn_blocking(move || {
            let files = write_snapshot_files(&dir, &window, &page);
            prune_old_snapshots(&dir, &lock);
            (page, files)
        })
        .await;
        (page, files) = match written {
            Ok((page, result)) => (page, Some(result)),
            Err(e) => return Response::error(id.to_string(), format!("DOM snapshot failed: {e}")),
        };
    }

    let mut entry = page.take_entry(&options, at, timestamp);
    entry.refs = entry.snapshot_refs.clone();
    // The other modes assign no refs.
    entry.snapshot_at = (mode == "ai").then_some(at);
    let mut meta = page.meta;
    let mut reply = Map::new();
    match files {
        Some(Ok(files)) => {
            let refs_path = files.refs_path.to_string_lossy();
            meta.insert("snapshotId".into(), json!(files.snapshot_id));
            meta.insert("subtreeFiles".into(), Value::Array(files.subtrees));
            meta.insert("allRefsPath".into(), json!(refs_path));
            entry.snapshot_id = Some(files.snapshot_id);
        }
        Some(Err(e)) => {
            // Sending the rows inline instead would break the caller's budget.
            // Search still finds them, and then their refs become usable.
            entry.refs = RefMap::deserialize(&page.refs).unwrap_or_default();
            meta.insert("splitFailed".into(), json!(true));
            meta.insert("splitError".into(), json!(e.to_string()));
        }
        None => {
            reply.insert("subtrees".into(), json!([]));
            if include_refs {
                reply.insert("allRefs".into(), page.all_refs);
            }
        }
    }
    if include_refs {
        reply.insert("refs".into(), page.refs);
    } else {
        meta.remove("semanticCoverage");
    }
    reply.insert("snapshot".into(), json!(entry.snapshot));
    reply.insert("meta".into(), Value::Object(meta));

    if selector.is_some() {
        turn.merge(entry.refs).await;
    } else {
        turn.store(entry).await;
    }
    Response::success(id.to_string(), Value::Object(reply))
}

/// Files with everything a budgeted snapshot left out of its reply.
struct SnapshotFiles {
    snapshot_id: String,
    /// Name, label, path and size of each subtree file.
    subtrees: Vec<Value>,
    refs_path: PathBuf,
}

fn write_snapshot_files(
    snapshots_dir: &Path,
    window_id: &str,
    page: &PageSnapshot,
) -> std::io::Result<SnapshotFiles> {
    let snapshot_id = uuid::Uuid::new_v4().to_string();
    let dir = snapshots_dir.join(&snapshot_id);
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&dir)?;

    let save = |name: &str, text: &str| {
        let path = dir.join(name);
        let partial = dir.join(format!("{name}.tmp"));
        fs::write(&partial, text)?;
        fs::rename(&partial, &path)?;
        Ok::<_, std::io::Error>(path)
    };
    let write_all = || {
        let mut subtrees = Vec::with_capacity(page.subtrees.len());
        for (i, subtree) in page.subtrees.iter().enumerate() {
            let name = format!("subtree-{i}.txt");
            let path = save(&name, &subtree.content)?;
            subtrees.push(json!({
                "name": name,
                "label": subtree.label,
                "path": path.to_string_lossy(),
                // The page's own estimate: 3.5 characters per token.
                "estimatedTokens": (subtree.content.chars().count() * 2).div_ceil(7),
            }));
        }
        save("layout.txt", &page.snapshot)?;
        let refs_path = save("refs.json", &format!("{:#}", page.ref_table()))?;
        let meta = json!({
            "snapshotId": snapshot_id,
            "timestamp": now_ms(),
            "windowId": window_id,
            "refs": refs_path.to_string_lossy(),
            "files": subtrees,
        });
        save("meta.json", &format!("{meta:#}"))?;
        Ok((subtrees, refs_path))
    };
    match write_all() {
        Ok((subtrees, refs_path)) => Ok(SnapshotFiles {
            snapshot_id,
            subtrees,
            refs_path,
        }),
        Err(e) => {
            let _ = fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

/// Prune old snapshot sessions, keeping the newest `MAX_SESSIONS`.
/// Uses a std::sync::Mutex to serialize pruning across concurrent calls.
fn prune_old_snapshots(snapshots_dir: &Path, lock: &std::sync::Mutex<()>) {
    const MAX_SESSIONS: usize = 5;

    let _guard = match lock.lock() {
        Ok(g) => g,
        Err(_) => return, // poisoned lock, skip pruning
    };

    let entries = match fs::read_dir(snapshots_dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    // Collect dirs with mtime for reliable ordering (UUID v4 is random)
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            e.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| (t, e.path()))
        })
        .collect();

    // Sort newest first by mtime
    dirs.sort_unstable_by_key(|(t, _)| std::cmp::Reverse(*t));
    let dirs: Vec<PathBuf> = dirs.into_iter().map(|(_, p)| p).collect();

    if dirs.len() <= MAX_SESSIONS {
        return;
    }

    // Canonicalize the snapshots_dir once for symlink protection.
    let canonical_parent = match fs::canonicalize(snapshots_dir) {
        Ok(p) => p,
        Err(_) => return,
    };

    for dir in dirs.into_iter().skip(MAX_SESSIONS) {
        // Symlink protection: verify the resolved path lives under snapshots_dir.
        if let Ok(canonical) = fs::canonicalize(&dir)
            && canonical.starts_with(&canonical_parent)
        {
            let _ = fs::remove_dir_all(&canonical);
        }
    }
}

// ============ Cached DOM ============

/// The last known DOM of a window. The page is read only when there is no copy
/// or it has changed since.
pub async fn get_cached_dom(
    id: &str,
    window_id: &str,
    max_chars: Option<usize>,
    include_html: bool,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let max_chars = max_chars.unwrap_or(DEFAULT_MAX_CHARS);
    let report = |cached| move |entry: &mut _| dom_report(entry, cached, max_chars, include_html);
    if let Some(report) = state.read_dom(window_id, false, report(true)).await {
        return Response::success(id.to_string(), report);
    }
    let read = read_page_dom(id, window_id, bridge, state).await;
    // An old answer beats none, as long as it says so.
    let old = read.is_err();
    let Some(mut report) = state.read_dom(window_id, true, report(old)).await else {
        return match read {
            Ok(()) => page_not_ready(id),
            Err(response) => *response,
        };
    };
    if let Err(response) = read
        && let ResponsePayload::Error { error } = response.payload
    {
        report["warning"] = json!(format!("This may be outdated. {error}"));
    }
    Response::success(id.to_string(), report)
}

fn page_not_ready(id: &str) -> Response {
    let message = "The page has no elements yet; it may still be loading";
    let error = WorkflowError::new("page_not_ready", "executing", message);
    let outcome = ExecutionOutcome::failed(error, EffectStatus::None);
    Response::outcome_error(id.to_string(), outcome)
}

/// Read snapshot, text and HTML from the page into the cache.
async fn read_page_dom(
    id: &str,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Result<(), Box<Response>> {
    let deadline = deadline_in(OWN_SNAPSHOT_MS);
    let turn = ref_turn(id, deadline, window_id, state).await?;
    let (at, timestamp) = (Instant::now(), now_ms());
    let options = PageOptions::whole_page("ai", turn.ref_start(), TIME_BUDGET_MS);
    let snapshot = options.script();
    let script = format!(
        r#"(() => {{
            const page = {snapshot};
            if (page.error) return page;
            const {{ innerText, innerHTML }} = document.body;
            return {{ ...page, textContent: innerText.substring(0, {PAGE_TEXT_LIMIT}), html: innerHTML.substring(0, {PAGE_HTML_LIMIT}) }};
        }})()"#
    );
    let mut page = page_snapshot(id, "DOM read", &script, deadline, window_id, bridge).await?;
    if page.snapshot.is_empty() {
        return Err(Box::new(page_not_ready(id)));
    }
    let mut entry = page.take_entry(&options, at, timestamp);
    entry.text_timestamp = timestamp;
    entry.current_at = Some(at);
    entry.text_content = page.text_content;
    entry.html = page.html;
    turn.store(entry).await;
    Ok(())
}

/// Where to cut `text`: at `at`, or before it rather than in a character or in a
/// ref. `e27` cut to `e2` would be another element.
fn cut_at(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let is_digit = |c: char| c.is_ascii_digit();
    let before = text[..at].trim_end_matches(is_digit);
    let in_row = before.ends_with("ref=e") && text[at..].starts_with(is_digit);
    // The mark that a snapshot leaves in the HTML. At the end of the text it may
    // be cut too: the page itself shortens long HTML.
    let in_mark = before.ends_with("ref=\"e");
    if in_row || in_mark {
        return before.len();
    }
    at
}

/// At most `max_chars` characters of `text`, and how many it has.
fn clip(text: &str, max_chars: usize) -> (&str, usize) {
    let end = text
        .char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(at, _)| at);
    (&text[..cut_at(text, end)], text.chars().count())
}

fn dom_report(entry: &mut DomEntry, cached: bool, max_chars: usize, include_html: bool) -> Value {
    let (rows, snapshot_chars) = clip(&entry.snapshot, max_chars);
    let mut truncated = rows.len() < entry.snapshot.len();
    let rows = match rows.rsplit_once('\n') {
        _ if !truncated => rows,
        Some((whole_rows, _)) => whole_rows,
        None => "",
    }
    .to_string();
    if !truncated {
        // The caller gets the whole snapshot, as from `dom_snapshot`.
        entry.snapshot_at = entry.snapshot_at.max(entry.current_at);
    }
    entry.show_refs(&rows);
    let (text, text_chars) = clip(&entry.text_content, max_chars);
    let (html, html_chars) = clip(&entry.html, max_chars);
    truncated |= text.len() < entry.text_content.len()
        || entry.text_content.encode_utf16().count() >= PAGE_TEXT_LIMIT;
    let now = now_ms();
    let text_read = (entry.text_timestamp > 0).then_some(entry.text_timestamp);
    let mut report = json!({
        "window_id": entry.window_id,
        "snapshot": rows,
        "snapshot_mode": entry.snapshot_mode,
        "text_content": text,
        "lengths": { "snapshot": snapshot_chars, "text_content": text_chars, "html": html_chars },
        "meta": entry.meta,
        "refs": entry.latest_refs().collect::<HashMap<_, _>>(),
        "timestamp": entry.timestamp,
        "snapshot_age_ms": now.saturating_sub(entry.timestamp),
        "text_timestamp": text_read,
        "text_age_ms": text_read.map(|at| now.saturating_sub(at)),
        "cached": cached,
    });
    if include_html {
        truncated |=
            html.len() < entry.html.len() || entry.html.encode_utf16().count() >= PAGE_HTML_LIMIT;
        report["html"] = json!(html);
    }
    if let Some(snapshot_id) = &entry.snapshot_id {
        report["snapshot_id"] = json!(snapshot_id);
    }
    report["truncated"] = json!(truncated);
    report
}

// ============ Element Operations ============

#[allow(clippy::too_many_arguments)]
pub async fn find_element(
    id: &str,
    selector: &str,
    strategy: &str,
    target: Option<&str>,
    limit: Option<usize>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let target = target.unwrap_or("text");
    if selector.trim().is_empty() {
        return invalid_arguments(id, "selector is empty");
    }
    if !matches!(strategy, "css" | "xpath" | "text" | "regex") {
        let message = format!("Unknown strategy '{strategy}' (expected css, xpath, text or regex)");
        return invalid_arguments(id, message);
    }
    if strategy == "regex" && !matches!(target, "text" | "class" | "id" | "attr" | "all") {
        let message =
            format!("Unknown regex target '{target}' (expected text, class, id, attr or all)");
        return invalid_arguments(id, message);
    }
    let deadline = deadline_in(FIND_MS);
    let turn = match ref_turn(id, deadline, window_id, state).await {
        Ok(turn) => turn,
        Err(response) => return *response,
    };
    let query = json!({
        "selector": selector,
        "strategy": strategy,
        "target": target,
        "limit": limit.unwrap_or(DEFAULT_FOUND).min(MAX_FOUND),
        "refStart": turn.ref_start(),
    });
    let script = format!("({FIND_JS})({query}, ({TEXT_JS}))");
    let mut found = match bridge
        .execute_js_for_window_typed(&script, ms_until(deadline), window_id)
        .await
    {
        Ok(result) => result,
        Err(e) => return read_only_error_response(id, "Find element", e),
    };
    if let Some(outcome) = page_failure(&found) {
        return Response::outcome_error(id.to_string(), outcome);
    }
    let mut refs = RefMap::new();
    let elements = found.get_mut("elements").and_then(Value::as_array_mut);
    let elements = elements.into_iter().flatten();
    for element in elements.filter_map(Value::as_object_mut) {
        let entry = element.remove("entry").map(RefEntry::deserialize);
        let ref_id = element.get("ref").and_then(Value::as_str);
        if let (Some(ref_id), Some(Ok(entry))) = (ref_id, entry) {
            refs.insert(ref_id.to_string(), entry);
        }
    }
    turn.merge(refs.clone()).await;
    if let Some(reply) = found.as_object_mut() {
        reply.insert("refs".into(), json!(refs));
    }
    Response::success(id.to_string(), found)
}

pub async fn get_styles(
    id: &str,
    selector: &str,
    properties: Option<&[String]>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let props_filter = styles_filter_js(properties);

    let target = match resolver_block(state, window_id, selector, "el").await {
        Ok(js) => js,
        Err(e) => return Response::not_dispatched(id.to_string(), "ref_not_cached", e),
    };
    let script = format!(
        r#"(() => {{
            {target}
            const computed = getComputedStyle(el);
            {props_filter}
            const styles = {{}};
            if (filter) {{
                filter.forEach(p => {{ styles[p] = computed.getPropertyValue(p); }});
            }} else {{
                for (let i = 0; i < computed.length; i++) {{
                    const prop = computed[i];
                    styles[prop] = computed.getPropertyValue(prop);
                }}
            }}
            return {{ selector: {sel}, styles }};
        }})()"#,
        sel = js_string(selector),
        props_filter = props_filter,
        target = target,
    );

    match bridge
        .execute_js_for_window_typed(&script, 5_000, window_id)
        .await
    {
        Ok(result) => match page_failure(&result) {
            Some(outcome) => Response::outcome_error(id.to_string(), outcome),
            None => Response::success(id.to_string(), result),
        },
        Err(e) => read_only_error_response(id, "Get styles", e),
    }
}

pub async fn get_pointed_element(id: &str, state: &PluginState) -> Response {
    match state.take_pointed_element().await {
        Some(element) => Response::success(id.to_string(), element),
        None => Response::not_dispatched(
            id.to_string(),
            "target_not_found",
            "No pointed element. User must Alt+Shift+Click an element first.",
        ),
    }
}

// ============ Snapshot search ============

/// Search every row of the page, those a token budget left out included.
#[allow(clippy::too_many_arguments)]
pub async fn search_snapshot(
    id: &str,
    pattern: &str,
    context: usize,
    mode: &str,
    fresh: bool,
    window_id: &str,
    state: &PluginState,
    bridge: &Bridge,
) -> Response {
    if let Some(message) = mode_error(mode) {
        return invalid_arguments(id, message);
    }
    let pattern = match Regex::new(pattern) {
        Ok(pattern) => pattern,
        Err(e) => return invalid_arguments(id, format!("Invalid regex: {e}")),
    };
    let context = context.min(10);
    if !fresh {
        let mut cache = state.dom_cache.lock().await;
        if let Some(entry) = cache.get_mut(window_id)
            && entry.snapshot_mode == mode
            && state.is_current(entry, entry.whole_page_at)
            && let Some(at) = entry.whole_page_at
        {
            let report = search_report(&pattern, context, entry, at, true);
            return Response::success(id.to_string(), report);
        }
    }

    let deadline = deadline_in(OWN_SNAPSHOT_MS);
    let turn = match ref_turn(id, deadline, window_id, state).await {
        Ok(turn) => turn,
        Err(response) => return *response,
    };
    let (at, timestamp) = (Instant::now(), now_ms());
    let options = PageOptions::whole_page(mode, turn.ref_start(), SEARCH_BUDGET_MS);
    let script = options.script();
    let mut page =
        match page_snapshot(id, "Snapshot search", &script, deadline, window_id, bridge).await {
            Ok(page) => page,
            Err(response) => return *response,
        };
    let mut entry = page.take_entry(&options, at, timestamp);
    if entry.snapshot.lines().count() < 2 {
        // Nothing but the root. Zero matches would read as proof of absence.
        return page_not_ready(id);
    }
    let report = search_report(&pattern, context, &mut entry, at, false);
    if mode == "ai" {
        turn.store(entry).await;
    }
    Response::success(id.to_string(), report)
}

/// Rows about the snapshot itself: headers, and what stands in for rows that
/// are elsewhere. Their labels repeat names, so matching them counts twice.
fn is_marker(row: &str) -> bool {
    let row = row.trim_start();
    row.starts_with('#') || row.starts_with("- [") || row.starts_with("- ... ")
}

fn search_report(
    pattern: &Regex,
    context: usize,
    entry: &mut DomEntry,
    at: Instant,
    cached: bool,
) -> Value {
    let mut matches = Vec::new();
    let mut total = 0;
    let mut room = MAX_MATCH_BYTES;
    let mut first_line = 1;
    for text in std::iter::once(&entry.snapshot).chain(&entry.subtrees) {
        let rows: Vec<&str> = text.lines().collect();
        // Rows shown around one match are not repeated around the next.
        let mut shown = 0;
        for (i, row) in rows.iter().enumerate() {
            let Some(found) = pattern.find(row).filter(|_| !is_marker(row)) else {
                continue;
            };
            total += 1;
            if room == 0 {
                continue;
            }
            let end = (i + context + 1).min(rows.len());
            let start = i.saturating_sub(context).max(shown);
            let content = shorten(row, found.range());
            let around: Vec<String> = rows[start..end]
                .iter()
                .map(|row| shorten(row, 0..0))
                .collect();
            // 50 for the JSON around a match.
            let size = 50 + content.len() + around.iter().map(String::len).sum::<usize>();
            if size > room && !matches.is_empty() {
                room = 0;
                continue;
            }
            room = room.saturating_sub(size);
            shown = end;
            matches.push(json!({
                "line": first_line + i,
                "content": content,
                "context": around,
            }));
        }
        first_line += rows.len();
    }
    let truncated = matches.len() < total;
    let matches = Value::Array(matches);
    entry.show_refs(&matches.to_string());
    let mut report = json!({
        "truncated": truncated,
        "matches": matches,
        "total": total,
        "pattern": pattern.as_str(),
        "cached": cached,
        "ageMs": at.elapsed().as_millis() as u64,
    });
    if entry.meta.truncated {
        let reason = entry.meta.truncated_reason.as_deref();
        report["snapshotTruncated"] = json!(reason.unwrap_or("unknown"));
    }
    if total == 0 {
        // This would read as proof that a text is not on the page.
        let mode = entry.snapshot_mode.as_str();
        let reason = match mode {
            "accessibility" => "cuts each text at 200 characters and splits it at inner tags",
            "structure" => "leaves out all text",
            _ => "leaves out text that names no element, such as paragraphs and messages",
        };
        report["hint"] = json!(format!(
            "The text may still be on the page: mode {mode} {reason}. Look for it with webview_find_element, strategy text or regex."
        ));
    }
    report
}

/// A row as long as a whole card's text keeps its start, the part around `hit`,
/// its ref and its end.
fn shorten(row: &str, hit: Range<usize>) -> String {
    const EDGE: usize = 140;
    const AROUND: usize = 80;
    /// Longer than any ref, so that it also shows what comes next.
    const REF: usize = 40;
    if row.len() <= MAX_ROW_BYTES {
        return row.to_string();
    }
    let hit_end = hit.end.min(hit.start + AROUND);
    let mut parts = vec![
        (0, EDGE),
        (hit.start.saturating_sub(AROUND), hit_end + AROUND),
        (row.len() - EDGE, row.len()),
    ];
    // The ref stands between the name and the description, which are page text
    // and may hold something like it. A quote in the name has a backslash before
    // it, so `description="` is not found there.
    let (before, _) = row.split_once("description=\"").unwrap_or((row, ""));
    if let Some(at) = before.rfind("[ref=e") {
        // From the quote that ends the name.
        let from = at.saturating_sub(2);
        parts.push((from, from + REF));
    }
    parts.sort_unstable();
    let mut short = String::new();
    let mut last = 0;
    for (from, to) in parts {
        let from = cut_at(row, from).max(last);
        let to = cut_at(row, to.min(row.len()));
        if from < to {
            if from > last {
                short.push_str(" ... ");
            }
            short.push_str(&row[from..to]);
            last = to;
        }
    }
    short
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{run_native_harness, test_page_message, test_queued_bridge};
    use std::cell::RefCell;
    use tokio::sync::mpsc::UnboundedReceiver;

    /// The plugin with one connected page.
    struct App {
        state: PluginState,
        bridge: Bridge,
        sent: UnboundedReceiver<String>,
    }

    impl App {
        async fn new() -> Self {
            let dir = format!("connector-snapshot-{}", uuid::Uuid::new_v4());
            let (bridge, sent) = test_queued_bridge().await;
            Self {
                state: PluginState::new(std::env::temp_dir().join(dir)).unwrap(),
                bridge,
                sent,
            }
        }

        /// Run a WebSocket command, answering each script it sends with
        /// `page(script)`. Returns the reply and those scripts.
        async fn run(
            &mut self,
            command: Value,
            page: impl Fn(&str) -> Value,
        ) -> (Value, Vec<String>) {
            let request = serde_json::from_value(command.clone()).unwrap();
            let (bridge, state) = (&self.bridge, &self.state);
            // Boxed, because a test keeps the future of each call it makes.
            let call = crate::server::handle_command("id".into(), request, bridge, None, state);
            let mut call = Box::pin(call);
            let mut scripts = Vec::new();
            let reply = loop {
                tokio::select! {
                    reply = &mut call => break json!(reply),
                    Some(sent) = self.sent.recv() => {
                        let sent: Value = serde_json::from_str(&sent).unwrap();
                        let script = sent["script"].as_str().unwrap();
                        let mut answer = page(script);
                        answer["id"] = sent["id"].clone();
                        scripts.push(script.to_string());
                        test_page_message(bridge, answer).await;
                    }
                }
            };
            let quarantined = state.workflow.resources.quarantined();
            assert_eq!(quarantined, 0, "reads block nothing: {command}: {reply}");
            (reply, scripts)
        }

        /// Make what is cached of the page 10 s older.
        async fn wait_10_s(&self) {
            let mut cache = self.state.dom_cache.lock().await;
            let entry = cache.get_mut("main").unwrap();
            for at in [&mut entry.current_at, &mut entry.whole_page_at] {
                *at = at.and_then(|at| at.checked_sub(Duration::from_secs(10)));
            }
        }

        async fn cached_name(&self, ref_id: &str) -> Option<String> {
            let refs = self.state.get_dom("main").await?.refs;
            refs.get(ref_id).map(|entry| entry.name.clone())
        }
    }

    impl Drop for App {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.state.log_dir);
        }
    }

    /// The options a script gives the page's snapshot function.
    fn options(script: &str) -> Value {
        let (_, rest) = script.split_once("__CONNECTOR_SNAPSHOT__(").expect(script);
        let mut values = serde_json::Deserializer::from_str(rest).into_iter();
        values.next().unwrap().unwrap()
    }

    /// The first number that a script allows for new refs.
    fn ref_start(script: &str) -> usize {
        let (_, rest) = script.split_once(r#""refStart":"#).expect(script);
        let number = rest.split(|c: char| !c.is_ascii_digit()).next();
        number.unwrap().parse().unwrap()
    }

    fn refs(numbers: Range<u64>, name: &str) -> Value {
        let entry = |n| {
            json!({"tag": "button", "role": "button", "name": name, "selector": "button",
                "identity": format!("id-{n}")})
        };
        Value::Object(numbers.map(|n| (format!("e{n}"), entry(n))).collect())
    }

    /// A snapshot as the page answers it when every row fits.
    fn shown(rows: &str, refs: Value) -> Value {
        json!({"result": {
            "snapshot": rows, "refs": refs, "allRefs": null, "subtrees": [],
            "meta": {"elementCount": 4, "truncated": false, "split": false, "collapsedCount": 0,
                "semanticCoverage": {"iframe": "unsupported"}},
        }})
    }

    /// Two links and a button, numbered from where the script says.
    fn small_page(script: &str) -> Value {
        let first = options(script)["refStart"].as_u64().unwrap();
        let rows = [
            "- body".to_string(),
            format!(r#"  - link "Docs \"v2\"" [ref=e{first}]"#),
            format!(r#"  - link "Home" [ref=e{}]"#, first + 1),
            format!(r#"  - button "Save" [ref=e{}]"#, first + 2),
        ];
        shown(&rows.join("\n"), refs(first..first + 3, "small"))
    }

    /// A page that numbers its buttons as the real one does: one that stays keeps
    /// its ref, and a new one gets the next number.
    struct Page {
        id: String,
        /// The name of the button that got each number.
        numbered: RefCell<Vec<Option<String>>>,
    }

    impl Page {
        fn new(id: String) -> Self {
            let numbered = RefCell::default();
            Self { id, numbered }
        }

        /// Answer any read while the page has these buttons.
        fn read(&self, script: &str, buttons: &[&str]) -> Value {
            let mut numbered = self.numbered.borrow_mut();
            if numbered.len() < ref_start(script) {
                numbered.resize(ref_start(script), None);
            }
            let mut rows = "- body".to_string();
            let mut refs = Map::new();
            let mut elements = Vec::new();
            for name in buttons {
                let held = numbered.iter().position(|n| n.as_deref() == Some(name));
                let number = held.unwrap_or_else(|| {
                    numbered.push(Some(name.to_string()));
                    numbered.len() - 1
                });
                let ref_id = format!("e{number}");
                let entry = json!({"tag": "button", "name": name, "selector": "button",
                    "identity": format!("{}.{number}", self.id)});
                rows += &format!("\n  - button {name:?} [ref={ref_id}]");
                elements.push(json!({"tag": "button", "ref": ref_id, "entry": entry}));
                refs.insert(ref_id, entry);
            }
            if script.contains("__CONNECTOR_SNAPSHOT__") {
                return shown(&rows, refs.into());
            }
            json!({"result": {"count": buttons.len(), "truncated": false, "elements": elements}})
        }
    }

    /// Rows and refs that a token budget keeps out of the inline text.
    fn budgeted_page(_: &str) -> Value {
        let rows = r#"- body [ref=e0]
  - [subtree: list "Orders"] (14 tokens, see subtrees[0])
  - ... 2 more row items"#;
        let mut reply = shown(rows, refs(0..1, "body"));
        let page = &mut reply["result"];
        page["allRefs"] = refs(0..3, "order");
        page["meta"]["split"] = json!(true);
        page["subtrees"] = json!([
            {"label": "list \"Orders\"", "content": "- list \"Orders\"\n  - button \"Pay \\\"A1\\\"\" [ref=e1]"},
            {"label": "... 2 more row items", "content": "- row \"B2\"\n- row \"C3\" [ref=e2]"},
        ]);
        reply
    }

    fn no_page(script: &str) -> Value {
        panic!("nothing should reach the page: {script}")
    }

    fn failing_page(_: &str) -> Value {
        json!({"error": "Error: boom", "effect": "possible"})
    }

    #[tokio::test]
    async fn rejected_requests_never_reach_the_page() {
        let mut app = App::new().await;
        for command in [
            json!({"type": "search_snapshot", "pattern": "("}),
            json!({"type": "search_snapshot", "pattern": "a", "mode": "bogus"}),
            json!({"type": "dom_snapshot", "mode": "bogus"}),
            json!({"type": "dom_snapshot", "time_budget_ms": 0}),
            json!({"type": "dom_snapshot", "time_budget_ms": 10_001}),
            json!({"type": "find_element", "selector": " "}),
            json!({"type": "find_element", "selector": "a", "strategy": "bogus"}),
            json!({"type": "find_element", "selector": "a", "strategy": "regex", "target": "bogus"}),
            json!({"type": "get_styles", "selector": "@e9"}),
            json!({"type": "get_pointed_element"}),
        ] {
            let code = match command["type"].as_str().unwrap() {
                "get_styles" => "ref_not_cached",
                "get_pointed_element" => "target_not_found",
                _ => "invalid_arguments",
            };
            let (reply, _) = app.run(command.clone(), no_page).await;
            let outcome = &reply["outcome"];
            assert_eq!(outcome["execution"], "not_dispatched", "{command}: {reply}");
            assert_eq!(outcome["error"]["code"], code, "{command}: {reply}");
        }
    }

    #[tokio::test]
    async fn search_reads_rows_with_quotes_and_newlines() {
        let mut app = App::new().await;
        let links = json!({"type": "search_snapshot", "pattern": r"^\s*- link", "context": 1});
        let (reply, scripts) = app.run(links, small_page).await;
        assert_eq!(scripts.len(), 1);
        let found = &reply["result"];
        assert_eq!(found["cached"], false);
        assert_eq!(found["total"], 2, "{reply}");
        assert_eq!(found["truncated"], false);
        let docs = r#"  - link "Docs \"v2\"" [ref=e0]"#;
        let home = r#"  - link "Home" [ref=e1]"#;
        let save = r#"  - button "Save" [ref=e2]"#;
        assert_eq!(
            found["matches"],
            json!([
                {"line": 2, "content": docs, "context": ["- body", docs, home]},
                {"line": 3, "content": home, "context": [save]},
            ])
        );

        let button = json!({"type": "search_snapshot", "pattern": "button \"Save\"", "context": 0});
        let (reply, _) = app.run(button, no_page).await;
        let found = &reply["result"];
        assert_eq!(
            found["cached"], true,
            "the text just read is searched again"
        );
        assert!(found["ageMs"].as_u64().unwrap() < 10_000);
        assert_eq!(found["total"], 1);
        assert_eq!(
            found["matches"],
            json!([{"line": 4, "content": save, "context": [save]}])
        );
    }

    #[tokio::test]
    async fn search_covers_the_rows_a_budget_left_out() {
        let mut app = App::new().await;
        let snapshot = json!({"type": "dom_snapshot"});
        app.run(snapshot, budgeted_page).await;
        let search = json!({"type": "search_snapshot", "pattern": "Orders|A1|row", "context": 0});
        let (reply, _) = app.run(search, no_page).await;
        let found = &reply["result"];
        assert_eq!(found["cached"], true);
        let matches = found["matches"].as_array().unwrap().iter();
        let rows: Vec<&str> = matches.filter_map(|row| row["content"].as_str()).collect();
        assert_eq!(
            rows,
            [
                r#"- list "Orders""#,
                r#"  - button "Pay \"A1\"" [ref=e1]"#,
                r#"- row "B2""#,
                r#"- row "C3" [ref=e2]"#,
            ],
            "but not the rows that stand for them"
        );
    }

    #[tokio::test]
    async fn search_reuses_only_a_recent_snapshot_of_the_whole_page() {
        let search = json!({"type": "search_snapshot", "pattern": "Save"});
        for (before, reused) in [
            (json!({"type": "dom_snapshot"}), true),
            (json!({"type": "dom_snapshot", "selector": "main"}), false),
            (json!({"type": "dom_snapshot", "max_depth": 2}), false),
            (json!({"type": "dom_snapshot", "mode": "structure"}), false),
            (
                json!({"type": "dom_snapshot", "react_enrich": false}),
                false,
            ),
            (
                json!({"type": "dom_snapshot", "follow_portals": false}),
                false,
            ),
            (json!({"type": "dom_snapshot", "shadow_dom": true}), false),
        ] {
            let mut app = App::new().await;
            app.run(before.clone(), small_page).await;
            let (reply, scripts) = app.run(search.clone(), small_page).await;
            assert_eq!(reply["result"]["cached"], reused, "{before}");
            assert_eq!(scripts.is_empty(), reused, "{before}");
            assert_eq!(reply["result"]["total"], 1, "{before}");
        }

        let mut app = App::new().await;
        let snapshot = json!({"type": "dom_snapshot"});
        let cut_short = |script: &str| {
            let mut reply = small_page(script);
            reply["result"]["meta"]["truncated"] = json!(true);
            reply["result"]["meta"]["truncatedReason"] = json!("time");
            reply
        };
        app.run(snapshot.clone(), cut_short).await;
        let (reply, _) = app.run(search.clone(), cut_short).await;
        assert_eq!(reply["result"]["cached"], false, "rows are missing");
        assert_eq!(reply["result"]["snapshotTruncated"], "time");

        app.run(snapshot.clone(), small_page).await;
        let mut fresh = search.clone();
        fresh["fresh"] = json!(true);
        let (reply, _) = app.run(fresh, small_page).await;
        assert_eq!(reply["result"]["cached"], false);
        assert_eq!(reply["result"]["snapshotTruncated"], Value::Null);

        for (resource, reused) in [
            ("ui/window/main", false),
            ("backend", false),
            ("ui/window/other", true),
        ] {
            app.run(snapshot.clone(), small_page).await;
            let resources = &app.state.workflow.resources;
            drop(resources.try_acquire(vec![resource.to_string()]).unwrap());
            let (reply, _) = app.run(search.clone(), small_page).await;
            assert_eq!(
                reply["result"]["cached"], reused,
                "after work on {resource}"
            );
        }

        app.run(snapshot.clone(), small_page).await;
        app.state.push_dom(change_notice()).await;
        let (reply, _) = app.run(search.clone(), small_page).await;
        assert_eq!(reply["result"]["cached"], false, "the page has changed");

        app.run(snapshot.clone(), small_page).await;
        app.state.dom_cache.page_started("main");
        let (reply, _) = app.run(search.clone(), small_page).await;
        assert_eq!(reply["result"]["cached"], false, "another page");

        let mut app = App::new().await;
        app.run(snapshot, small_page).await;
        app.wait_10_s().await;
        let (reply, _) = app.run(search, small_page).await;
        assert_eq!(reply["result"]["cached"], false, "too old");
    }

    #[tokio::test]
    async fn a_live_search_keeps_the_refs_callers_hold() {
        let mut app = App::new().await;
        app.run(json!({"type": "dom_snapshot"}), small_page).await;
        let search = json!({"type": "search_snapshot", "pattern": "Save", "fresh": true});
        let changed_page = |script: &str| {
            let first = options(script)["refStart"].as_u64().unwrap();
            let rows = format!("- body\n  - button \"Save\" [ref=e{first}]");
            shown(&rows, refs(first..first + 1, "searched"))
        };
        let (reply, scripts) = app.run(search, changed_page).await;
        let row = r#"  - button "Save" [ref=e3]"#;
        assert_eq!(reply["result"]["matches"][0]["content"], row);
        let sent = options(&scripts[0]);
        assert_eq!(sent["maxTokens"], 0, "every row is needed: {sent}");
        assert_eq!(sent["timeBudgetMs"], SEARCH_BUDGET_MS);
        assert_eq!(sent["stampRefs"], false);
        assert_eq!(app.cached_name("e0").await.as_deref(), Some("small"));
        assert_eq!(app.cached_name("e3").await.as_deref(), Some("searched"));
    }

    #[tokio::test]
    async fn repeated_reads_do_not_push_out_the_refs_callers_hold() {
        let mut app = App::new().await;
        app.run(json!({"type": "dom_snapshot"}), small_page).await;
        let large_page = |script: &str| {
            let first = options(script)["refStart"].as_u64().unwrap();
            let rows = (first..first + 1_000).map(|n| format!("  - row \"R{n}\" [ref=e{n}]"));
            let rows: Vec<String> = std::iter::once("- body".into()).chain(rows).collect();
            shown(&rows.join("\n"), refs(first..first + 1_000, "large"))
        };
        for _ in 0..11 {
            let search = json!({"type": "search_snapshot", "pattern": "R\\d*77\\b", "context": 0, "fresh": true});
            app.run(search, large_page).await;
            let lookup = json!({"type": "get_cached_dom", "max_chars": 1});
            app.run(lookup, large_page).await;
        }
        assert_eq!(app.cached_name("e0").await.as_deref(), Some("small"));
        let cached = app.state.get_dom("main").await.unwrap();
        assert_eq!(cached.refs.len(), 3 + 11 * 10, "and those a search found");
    }

    #[tokio::test]
    async fn a_page_without_elements_is_not_an_empty_search_result() {
        let mut app = App::new().await;
        let search = json!({"type": "search_snapshot", "pattern": "Save"});
        for rows in ["", "- body"] {
            let (reply, _) = app.run(search.clone(), |_| shown(rows, json!({}))).await;
            assert_eq!(reply["outcome"]["error"]["code"], "page_not_ready");
            assert_eq!(reply["outcome"]["execution"], "failed");
            assert_eq!(reply["outcome"]["effect"], "none");
        }
        let (reply, _) = app.run(search, failing_page).await;
        assert!(reply["error"].as_str().unwrap().contains("boom"), "{reply}");
        assert_eq!(reply["outcome"]["execution"], "failed");
    }

    #[tokio::test]
    async fn no_match_does_not_say_that_a_text_is_not_on_the_page() {
        let mut app = App::new().await;
        let no_name = "leaves out text that names no element";
        for (pattern, mode, cached, reason) in [
            ("Order saved", "ai", false, no_name),
            ("Order saved", "ai", true, no_name),
            ("Save", "ai", true, ""),
            ("Order saved", "structure", false, "leaves out all text"),
            ("Order saved", "accessibility", false, "cuts each text"),
            ("Save", "accessibility", false, ""),
        ] {
            let search = json!({"type": "search_snapshot", "pattern": pattern, "mode": mode});
            let (reply, _) = app.run(search, small_page).await;
            let found = &reply["result"];
            assert_eq!(found["cached"], cached, "{reply}");
            if reason.is_empty() {
                assert_eq!(found.get("hint"), None, "{reply}");
                continue;
            }
            assert_eq!(found["total"], 0);
            let hint = found["hint"].as_str().expect("a hint");
            let reason = format!("mode {mode} {reason}");
            assert!(hint.contains(&reason), "{hint}");
            assert!(hint.contains("webview_find_element"), "{hint}");
        }
    }

    #[tokio::test]
    async fn a_budgeted_snapshot_caches_every_ref_and_writes_the_rest_to_files() {
        let mut app = App::new().await;
        let snapshot = json!({"type": "dom_snapshot"});
        let (reply, scripts) = app.run(snapshot.clone(), budgeted_page).await;
        let result = &reply["result"];
        assert_eq!(options(&scripts[0])["maxTokens"], 4_000);
        assert_eq!(result["refs"].as_object().unwrap().len(), 1, "{result}");
        assert_eq!(result.get("subtrees"), None, "the files hold them");
        assert_eq!(result.get("allRefs"), None);
        assert_eq!(app.cached_name("e2").await.as_deref(), Some("order"));

        let meta = &result["meta"];
        assert_eq!(meta["collapsedCount"], 0, "page fields pass through");
        let read = |path: &Value| fs::read_to_string(path.as_str().unwrap()).unwrap();
        let read_refs =
            |meta: &Value| -> Value { serde_json::from_str(&read(&meta["allRefsPath"])).unwrap() };
        assert_eq!(read_refs(meta), refs(0..3, "order"));
        let files = &meta["subtreeFiles"];
        assert_eq!(files.as_array().unwrap().len(), 2);
        assert_eq!(files[0]["label"], "list \"Orders\"");
        assert_eq!(files[0]["estimatedTokens"], 14);
        let rows = "- row \"B2\"\n- row \"C3\" [ref=e2]";
        assert_eq!(read(&files[1]["path"]), rows);
        let session = Path::new(meta["allRefsPath"].as_str().unwrap());
        let session = session.parent().unwrap();
        assert!(session.ends_with(meta["snapshotId"].as_str().unwrap()));
        let layout = fs::read_to_string(session.join("layout.txt")).unwrap();
        assert_eq!(result["snapshot"], layout);
        assert!(session.join("meta.json").is_file());

        // Without a table of all refs, the inline ones are all there is.
        let no_table = |script: &str| {
            let mut reply = budgeted_page(script);
            reply["result"]["allRefs"] = Value::Null;
            reply
        };
        let (reply, _) = app.run(snapshot, no_table).await;
        assert_eq!(read_refs(&reply["result"]["meta"]), refs(0..1, "body"));
    }

    #[tokio::test]
    async fn rows_that_cannot_be_written_to_files_are_reported_and_searchable() {
        let mut app = App::new().await;
        fs::write(app.state.log_dir.join("snapshots"), "in the way").unwrap();
        let snapshot = json!({"type": "dom_snapshot"});
        let (reply, _) = app.run(snapshot, budgeted_page).await;
        let result = &reply["result"];
        assert_eq!(result["meta"]["splitFailed"], true, "{reply}");
        assert!(result["meta"]["splitError"].is_string());
        assert_eq!(result["meta"].get("allRefsPath"), None);
        assert_eq!(result.get("subtrees"), None, "they are over the budget");
        assert_eq!(app.cached_name("e0").await.as_deref(), Some("body"));
        assert_eq!(app.cached_name("e2").await, None, "nobody has seen it");
        let search = json!({"type": "search_snapshot", "pattern": "C3"});
        let (reply, _) = app.run(search, no_page).await;
        assert_eq!(reply["result"]["total"], 1);
        assert_eq!(app.cached_name("e2").await.as_deref(), Some("order"));
    }

    #[tokio::test]
    async fn refs_that_are_not_sent_are_still_cached() {
        let mut app = App::new().await;
        let page = |script: &str| {
            let mut reply = small_page(script);
            reply["result"]["allRefs"] = refs(0..4, "small");
            reply
        };
        let (reply, _) = app.run(json!({"type": "dom_snapshot"}), page).await;
        let result = &reply["result"];
        assert_eq!(result["refs"], refs(0..3, "small"), "sent by default");
        assert_eq!(result["allRefs"], refs(0..4, "small"));
        assert_eq!(result["subtrees"], json!([]));
        assert!(result["meta"]["semanticCoverage"].is_object());

        let mut app = App::new().await;
        let snapshot = json!({"type": "dom_snapshot", "include_refs": false});
        let (reply, _) = app.run(snapshot, page).await;
        let result = &reply["result"];
        assert_eq!((result.get("refs"), result.get("allRefs")), (None, None));
        assert_eq!(result["meta"].get("semanticCoverage"), None);
        assert_eq!(result["meta"]["elementCount"], 4);
        assert_eq!(app.cached_name("e3").await.as_deref(), Some("small"));
    }

    #[tokio::test]
    async fn a_scoped_snapshot_adds_its_refs_to_those_callers_hold() {
        let mut app = App::new().await;
        let full = json!({"type": "dom_snapshot"});
        let (_, scripts) = app.run(full.clone(), small_page).await;
        let sent = options(&scripts[0]);
        assert_eq!(sent["selector"], Value::Null);
        assert_eq!(sent["refStart"], 0);
        assert_eq!(sent["stampRefs"], true);
        assert_eq!(sent["timeBudgetMs"], 1_000);

        let selector = "[title=\"it's\"]";
        let scoped =
            json!({"type": "dom_snapshot", "selector": selector, "time_budget_ms": 10_000});
        let dialog = |_: &str| shown("- dialog [ref=e3]", refs(3..4, "scoped"));
        let (reply, scripts) = app.run(scoped.clone(), dialog).await;
        let sent = options(&scripts[0]);
        assert_eq!(sent["selector"], selector);
        assert_eq!(sent["refStart"], 3);
        assert_eq!(sent["timeBudgetMs"], 10_000);
        assert_eq!(reply["result"]["snapshot"], "- dialog [ref=e3]");
        assert_eq!(app.cached_name("e0").await.as_deref(), Some("small"));
        assert_eq!(app.cached_name("e3").await.as_deref(), Some("scoped"));

        for code in ["target_not_found", "invalid_arguments"] {
            let refusal = json!({"result": {"code": code, "error": "why", "dispatched": false}});
            let (reply, _) = app.run(scoped.clone(), |_| refusal.clone()).await;
            assert_eq!(reply["error"], "why");
            assert_eq!(reply["outcome"]["error"]["code"], code);
            assert_eq!(reply["outcome"]["execution"], "not_dispatched");
        }
        let cached = app.state.get_dom("main").await.unwrap();
        assert_eq!(cached.refs.len(), 4, "a failed snapshot changes nothing");
        assert!(cached.snapshot.contains("Docs"));

        let (_, scripts) = app.run(full, small_page).await;
        assert_eq!(options(&scripts[0])["refStart"], 4);
        let cached = app.state.get_dom("main").await.unwrap();
        assert_eq!(cached.refs.len(), 7, "a full snapshot takes none away");
    }

    #[tokio::test]
    async fn a_ref_means_the_same_element_to_every_client() {
        let mut app = App::new().await;
        let page = Page::new("page".into());
        let snapshot = json!({"type": "dom_snapshot"});
        let before = |script: &str| page.read(script, &["Save", "Delete"]);
        app.run(snapshot.clone(), before).await;
        // The page changes, and another client takes a snapshot.
        let after = |script: &str| page.read(script, &["Undo", "Delete"]);
        app.run(snapshot, after).await;
        for (ref_id, name) in [("e0", "Save"), ("e1", "Delete"), ("e2", "Undo")] {
            assert_eq!(app.cached_name(ref_id).await.as_deref(), Some(name));
        }
    }

    #[tokio::test]
    async fn the_latest_refs_are_those_of_the_last_snapshot_and_shown_since() {
        let mut app = App::new().await;
        let page = Page::new("page".into());
        let whole = json!({"type": "dom_snapshot"});
        let outline = json!({"type": "dom_snapshot", "max_depth": 2});
        let without_refs = json!({"type": "dom_snapshot", "mode": "structure"});
        let find = json!({"type": "find_element", "selector": "#row"});
        let search = json!({"type": "search_snapshot", "pattern": "Help", "context": 0});
        for (read, buttons, latest) in [
            (whole, &["Help", "Menu", "Row"][..], "Help Menu Row"),
            (outline, &["Menu"], "Menu"),
            (find, &["Row"], "Menu Row"),
            (without_refs, &[], "Menu Row"),
            (search, &["Help", "Menu", "Row"], "Help Menu Row"),
        ] {
            app.run(read.clone(), |script| page.read(script, buttons))
                .await;
            let dom = app.state.get_dom("main").await.unwrap();
            let mut names: Vec<_> = dom.latest_refs().map(|(_, entry)| &*entry.name).collect();
            names.sort_unstable();
            assert_eq!(names.join(" "), latest, "after {read}");
            assert_eq!(dom.refs.len(), 3, "the others still work");
        }
    }

    #[tokio::test]
    async fn no_read_of_a_new_page_or_window_repeats_a_number() {
        let mut app = App::new().await;
        let mut used = 0;
        for read in [
            json!({"type": "dom_snapshot"}),
            json!({"type": "dom_snapshot", "selector": "main"}),
            json!({"type": "search_snapshot", "pattern": "Save"}),
            json!({"type": "get_cached_dom"}),
            json!({"type": "find_element", "selector": "button"}),
        ] {
            for reopened in [false, true] {
                let page = Page::new(format!("page{used}"));
                let (reply, scripts) = app
                    .run(read.clone(), |script| page.read(script, &["Save"]))
                    .await;
                assert_eq!(ref_start(&scripts[0]), used, "{read}");
                let ref_id = format!("e{used}");
                assert!(reply.to_string().contains(&ref_id), "{reply}");
                assert_eq!(app.cached_name(&ref_id).await.as_deref(), Some("Save"));

                if reopened {
                    app.state.dom_cache.window_closed("main");
                } else {
                    app.state.dom_cache.page_started("main");
                }
                let styles = json!({"type": "get_styles", "selector": ref_id});
                let stale = json!({"result": {"code": "stale_ref", "error": "gone"}});
                let (reply, scripts) = app.run(styles, |_| stale.clone()).await;
                if reopened {
                    assert_eq!(reply["outcome"]["error"]["code"], "ref_not_cached");
                } else {
                    // The next page does not know this identity.
                    let lookup = format!("resolveRef(\"page{used}.{used}\"");
                    assert!(scripts[0].contains(&lookup), "{}", scripts[0]);
                }
                used += 1;
            }
        }
    }

    #[tokio::test]
    async fn a_read_behind_one_whose_page_hangs_fails_by_its_own_deadline() {
        let app = App::new().await;
        let hanging = app.state.number_refs("main").await;
        let turn = async |ms| ref_turn("id", deadline_in(ms), "main", &app.state).await;
        let reply = json!(turn(50).await.err().expect("the turn is taken"));
        assert_eq!(reply["outcome"]["execution"], "not_dispatched");
        assert_eq!(reply["outcome"]["error"]["code"], "resource_busy");
        drop(hanging);
        assert_eq!(turn(50).await.ok().unwrap().ref_start(), 0);
    }

    #[tokio::test]
    async fn modes_without_refs_leave_those_callers_hold() {
        let mut app = App::new().await;
        app.run(json!({"type": "dom_snapshot"}), small_page).await;
        for mode in ["structure", "accessibility"] {
            let snapshot = json!({"type": "dom_snapshot", "mode": mode});
            app.run(snapshot, |_| shown("- body", json!({}))).await;
            assert_eq!(app.cached_name("e0").await.as_deref(), Some("small"));
        }
    }

    #[test]
    fn a_selector_reaches_the_page_as_written_and_its_errors_come_back() {
        let selector = r#"a[title="it's \"new\" \\ ${x}"] > `b`"#;
        let scoped = PageOptions {
            selector: Some(selector),
            ..PageOptions::whole_page("ai", 7, 2_500)
        };
        let script = scoped.script();
        let run = format!("window.__CONNECTOR_RUN__('id', () => ({script}))");
        let case = |id: &str, page: &str| {
            let page = format!("window.__CONNECTOR_SNAPSHOT__ = options => {{ {page} }};");
            json!({"id": id, "strings": false, "scripts": [page, run]})
        };
        let throw = |fields: &str| format!("throw Object.assign(new Error('why'), {fields});");
        let cases = json!([
            case("options", "return options;"),
            case("missing", &throw("{ code: 'target_not_found' }")),
            case("malformed", &throw("{ name: 'SyntaxError' }")),
            case("broken", &throw("{}")),
        ]);
        let Some(out) = run_native_harness(&cases) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        let options = &out["options"]["result"];
        assert_eq!(options["selector"], selector);
        assert_eq!(options["refStart"], 7);
        assert_eq!(options["timeBudgetMs"], 2_500);
        for (id, code) in [
            ("missing", "target_not_found"),
            ("malformed", "invalid_arguments"),
        ] {
            let expected = json!({"code": code, "error": "why", "dispatched": false});
            assert_eq!(out[id]["result"], expected, "{}", out[id]);
        }
        assert_eq!(out["broken"]["error"], "why", "not the selector's fault");
    }

    /// What the page sends after it has changed.
    fn change_notice() -> DomEntry {
        DomEntry {
            window_id: "main".into(),
            snapshot_mode: "ai".into(),
            timestamp: now_ms(),
            ..Default::default()
        }
    }

    /// What a frontend sends to cache its DOM by itself.
    fn pushed(text: &str) -> DomEntry {
        DomEntry {
            window_id: "main".into(),
            html: format!("<p>{text}</p>"),
            text_content: text.into(),
            snapshot: "- body\n  - text \"One\"\n  - button \"Two\" [ref=e0]".into(),
            snapshot_mode: "ai".into(),
            refs: serde_json::from_value(refs(0..1, "pushed")).unwrap(),
            timestamp: now_ms(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn cached_dom_is_bounded_and_says_how_much_there_is() {
        let mut app = App::new().await;
        app.state.push_dom(pushed("h\u{e9}llo world")).await;
        let command = json!({"type": "get_cached_dom", "max_chars": 24});
        let (reply, _) = app.run(command, no_page).await;
        let dom = &reply["result"];
        assert_eq!(dom["cached"], true);
        assert_eq!(dom["snapshot"], "- body\n  - text \"One\"", "whole rows");
        assert_eq!(dom["text_content"], "h\u{e9}llo world");
        let lengths = json!({"snapshot": 47, "text_content": 11, "html": 18});
        assert_eq!(dom["lengths"], lengths);
        assert_eq!(dom["truncated"], true);
        assert_eq!(dom.get("html"), None, "only on request");
        assert_eq!(dom["refs"], json!({}), "the row with e0 is cut off");
        assert!(dom["snapshot_age_ms"].as_u64().unwrap() < 60_000);
        assert_eq!(dom["timestamp"], dom["text_timestamp"]);

        let command = json!({"type": "get_cached_dom", "include_html": true});
        let (reply, _) = app.run(command, no_page).await;
        assert_eq!(reply["result"]["html"], "<p>h\u{e9}llo world</p>");
        assert_eq!(reply["result"]["truncated"], false);
        assert_eq!(reply["result"]["refs"], refs(0..1, "pushed"));

        // The TypeScript command line looks refs up this way.
        let command = json!({"type": "get_cached_dom", "max_chars": 2, "include_html": true});
        let (reply, _) = app.run(command, no_page).await;
        assert_eq!(reply["result"]["text_content"], "h\u{e9}");
        assert_eq!(reply["result"]["html"], "<p");
        assert_eq!(reply["result"]["refs"], refs(0..1, "pushed"));
    }

    #[tokio::test]
    async fn without_a_current_copy_the_page_itself_is_read() {
        let mut app = App::new().await;
        let page = |script: &str| {
            let mut reply = small_page(script);
            reply["result"]["textContent"] = json!("Docs Home Save");
            reply["result"]["html"] = json!("<a>Docs</a>");
            reply
        };
        let command = json!({"type": "get_cached_dom", "include_html": true});
        let (reply, scripts) = app.run(command.clone(), page).await;
        assert_eq!(scripts.len(), 1);
        let dom = &reply["result"];
        assert_eq!(dom["cached"], false);
        assert!(dom["snapshot"].as_str().unwrap().contains("Save"));
        assert_eq!(dom["text_content"], "Docs Home Save");
        assert_eq!(dom["html"], "<a>Docs</a>");
        assert_eq!(dom["meta"]["elementCount"], 4);
        assert_eq!(dom["refs"], refs(0..3, "small"));
        assert!(app.cached_name("e2").await.is_some(), "its refs work");

        let (reply, _) = app.run(command.clone(), no_page).await;
        assert_eq!(reply["result"]["cached"], true);
        app.run(json!({"type": "dom_snapshot"}), small_page).await;
        let (reply, _) = app.run(command.clone(), no_page).await;
        assert_eq!(reply["result"]["text_content"], "Docs Home Save");
        let last = refs(3..6, "small");
        assert_eq!(reply["result"]["refs"], last, "of the last snapshot only");

        // The page changed after that: read it again. The TypeScript command line
        // looks up the refs of the last snapshot this way.
        app.state.push_dom(change_notice()).await;
        let lookup = json!({"type": "get_cached_dom", "max_chars": 1});
        let (reply, scripts) = app.run(lookup, page).await;
        assert_eq!(options(&scripts[0])["refStart"], 6);
        assert_eq!(reply["result"]["cached"], false);
        assert_eq!(reply["result"]["refs"], last);

        // The page does not report every change.
        app.wait_10_s().await;
        let (reply, scripts) = app.run(command.clone(), page).await;
        assert_eq!(options(&scripts[0])["refStart"], 9);
        assert_eq!(reply["result"]["cached"], false);
        let own = refs(9..12, "small");
        assert_eq!(reply["result"]["refs"], own, "the text shows all of it");
        assert!(app.cached_name("e0").await.is_some(), "but the others work");

        // What a command changed may not have been reported yet.
        for (resource, cached) in [("ui/window/other", true), ("ui/window/main", false)] {
            let resources = &app.state.workflow.resources;
            drop(resources.try_acquire(vec![resource.to_string()]).unwrap());
            let (reply, _) = app.run(command.clone(), page).await;
            assert_eq!(
                reply["result"]["cached"], cached,
                "after work on {resource}"
            );
        }
    }

    #[tokio::test]
    async fn an_outdated_copy_beats_none_and_says_so() {
        let mut app = App::new().await;
        let command = json!({"type": "get_cached_dom"});
        let loading_page = |_: &str| shown("", json!({}));
        let (reply, _) = app.run(command.clone(), failing_page).await;
        assert!(reply["error"].as_str().unwrap().contains("boom"), "{reply}");
        let (reply, _) = app.run(command.clone(), loading_page).await;
        assert_eq!(reply["outcome"]["error"]["code"], "page_not_ready");

        app.run(json!({"type": "dom_snapshot"}), small_page).await;
        let (reply, _) = app.run(command.clone(), failing_page).await;
        assert!(reply["result"]["warning"].is_string(), "{reply}");
        assert_eq!(reply["result"]["text_age_ms"], Value::Null, "never read");

        let mut app = App::new().await;
        let mut old = pushed("Old text");
        old.timestamp -= 10 * 60 * 1_000;
        app.state.push_dom(old).await;
        app.state.push_dom(change_notice()).await;
        for (page, reason) in [
            (failing_page as fn(&str) -> Value, "boom"),
            (loading_page, "no elements"),
        ] {
            let (reply, _) = app.run(command.clone(), page).await;
            let dom = &reply["result"];
            assert_eq!(dom["cached"], true, "{reply}");
            assert_eq!(dom["text_content"], "Old text");
            assert!(dom["text_age_ms"].as_u64().unwrap() >= 10 * 60 * 1_000);
            assert!(dom["warning"].as_str().unwrap().contains(reason), "{dom}");
        }
    }

    #[tokio::test]
    async fn refs_of_a_page_find_nothing_in_the_next_one() {
        let mut app = App::new().await;
        let mut from_a_frontend = pushed("Old text");
        for entry in from_a_frontend.refs.values_mut() {
            entry.identity = None;
        }
        app.state.push_dom(from_a_frontend).await;
        let command = json!({"type": "get_cached_dom"});
        app.run(command.clone(), no_page).await;
        let styles = json!({"type": "get_styles", "selector": "@e0"});
        let page = |_: &str| json!({"result": {"styles": {}}});
        let (_, scripts) = app.run(styles.clone(), page).await;
        assert!(scripts[0].contains("document.querySelector(__selector)"));

        app.state.dom_cache.page_started("main");
        let (reply, _) = app.run(command, failing_page).await;
        assert!(reply["result"]["warning"].is_string(), "{reply}");
        let dom = app.state.get_dom("main").await.unwrap();
        let latest = dom.latest_refs().next();
        assert!(latest.is_none(), "a label needs a snapshot of this page");
        let (_, scripts) = app.run(styles, page).await;
        assert!(scripts[0].contains(r#"resolveRef("""#), "{}", scripts[0]);
        assert!(!scripts[0].contains("document.querySelector"));
        assert!(scripts[0].contains("stale_ref"), "{}", scripts[0]);
    }

    #[tokio::test]
    async fn found_elements_bring_the_refs_the_page_gives_them() {
        let mut app = App::new().await;
        app.run(json!({"type": "dom_snapshot"}), small_page).await;
        let entry = |n: u64| refs(n..n + 1, "found")[format!("e{n}")].clone();
        let list = json!({"result": {"count": 30, "truncated": true, "elements": [
            {"tag": "li", "text": "One", "ref": "e4", "entry": entry(4)},
            {"tag": "li", "text": "Two", "ref": "e1", "entry": entry(1)},
        ]}});
        let find = json!({"type": "find_element", "selector": "li"});
        let (reply, scripts) = app.run(find, |_| list.clone()).await;
        assert!(scripts[0].contains(r#""limit":20"#));
        assert_eq!(ref_start(&scripts[0]), 3);
        let found = &reply["result"];
        assert_eq!(found["count"], 30);
        assert_eq!(found["truncated"], true);
        assert_eq!(
            found["elements"],
            json!([
                {"tag": "li", "text": "One", "ref": "e4"},
                {"tag": "li", "text": "Two", "ref": "e1"},
            ])
        );
        assert_eq!(found["refs"], json!({"e1": entry(1), "e4": entry(4)}));
        for (ref_id, name) in [("e0", "small"), ("e1", "found"), ("e4", "found")] {
            assert_eq!(app.cached_name(ref_id).await.as_deref(), Some(name));
        }

        let find = json!({"type": "find_element", "selector": "li", "limit": 5_000});
        let nothing = json!({"result": {"count": 0, "truncated": false, "elements": []}});
        let (reply, scripts) = app.run(find, |_| nothing.clone()).await;
        assert!(scripts[0].contains(r#""limit":1000"#));
        assert_eq!(reply["result"]["count"], 0);
        assert_eq!(reply["result"]["refs"], json!({}));
    }

    #[tokio::test]
    async fn what_the_page_refuses_is_definite_and_harmless() {
        let mut app = App::new().await;
        for (command, code) in [
            (
                json!({"type": "find_element", "selector": "(", "strategy": "regex"}),
                "invalid_arguments",
            ),
            (
                json!({"type": "get_styles", "selector": "#gone"}),
                "target_not_found",
            ),
        ] {
            let refusal = json!({"result": {"code": code, "error": "why", "dispatched": false}});
            let (reply, _) = app.run(command, |_| refusal.clone()).await;
            assert_eq!(reply["outcome"]["error"]["code"], code, "{reply}");
            assert_eq!(reply["outcome"]["execution"], "not_dispatched");
        }
    }

    #[test]
    fn long_results_are_shortened_but_every_match_is_counted() {
        let search = |snapshot: String| {
            let mut entry = DomEntry {
                snapshot,
                ..Default::default()
            };
            let pattern = Regex::new("needle").unwrap();
            search_report(&pattern, 1, &mut entry, Instant::now(), true)
        };
        let found = search("- row \"a needle in a haystack\"\n".repeat(5_000));
        assert_eq!(found["total"], 5_000);
        assert_eq!(found["truncated"], true);
        let size = found.to_string().len();
        assert!(size < 2 * MAX_MATCH_BYTES, "{size}");

        let filler = "\u{e9}".repeat(5_000);
        let found = search(format!(
            "- text \"{filler} needle {filler}\" [ref=e7]\n- text \"{filler}\" [ref=e8]"
        ));
        assert_eq!(found["total"], 1);
        assert_eq!(found["truncated"], false);
        let content = found["matches"][0]["content"].as_str().unwrap();
        assert!(content.starts_with("- text \"") && content.contains(" needle "));
        assert!(content.ends_with("[ref=e7]"), "{content}");
        assert!(content.len() <= MAX_ROW_BYTES, "{}", content.len());
        let next_row = found["matches"][0]["context"][1].as_str().unwrap();
        assert!(next_row.ends_with("[ref=e8]") && next_row.len() <= MAX_ROW_BYTES);
    }

    /// Everything in `text` that reads like a ref.
    fn refs_in(text: &str) -> Vec<&str> {
        let refs = text.match_indices("ref=e").map(|(at, _)| &text[at..]);
        let digits = |number: &str| number.bytes().take_while(u8::is_ascii_digit).count();
        refs.map(|rest| &rest[..5 + digits(&rest[5..])]).collect()
    }

    #[test]
    fn a_shortened_row_shows_its_ref_and_no_part_of_one() {
        // Page text may hold something like a ref.
        let text =
            |chars| -> String { "\u{e9} [ref=e98765] ".chars().cycle().take(chars).collect() };
        // The ref is at the start, in the middle, on every cut and at the end.
        let sizes = (0..800).map(|name| (name, 700));
        for (name, description) in sizes.chain((0..300).map(|description| (700, description))) {
            let named = format!("  - button \"{}\\\" [", text(name));
            let own = named.len()..named.len() + "ref=e1234567".len();
            let help = text(description);
            let row = format!("{named}ref=e1234567, pressed, description=\"{help}\"]");
            let in_name = cut_at(&named, 300)..cut_at(&named, 310);
            let in_help = row.len() - 10..row.len() - 5;
            for hit in [0..0, in_name, own, in_help] {
                let Some(found) = row.get(hit.clone()) else {
                    continue;
                };
                let short = shorten(&row, hit);
                assert!(short.contains(found), "{found} in {short}");
                assert!(short.contains("\" [ref=e1234567, "), "{short}");
                assert!(short.len() <= MAX_ROW_BYTES, "{}", short.len());
                let refs = refs_in(&row);
                for shown in refs_in(&short) {
                    let whole = refs.contains(&shown) || shown == "ref=e";
                    assert!(whole, "{shown} in {short}");
                }
            }
        }
    }

    #[test]
    fn a_match_makes_only_its_own_ref_usable() {
        let row = |n: usize| {
            let (name, help) = ("n".repeat(100 + n), "help ".repeat(100));
            format!("- button \"{n} {name}\" [ref=e{n}, description=\"{help}\"]")
        };
        let rows: Vec<_> = (0..100).map(row).collect();
        let mut entry = DomEntry {
            snapshot: rows.join("\n"),
            snapshot_refs: serde_json::from_value(refs(0..100, "n")).unwrap(),
            ..Default::default()
        };
        for n in 0..100 {
            let pattern = Regex::new(&format!("\"{n} ")).unwrap();
            let found = search_report(&pattern, 0, &mut entry, Instant::now(), true);
            assert_eq!(found["total"], 1);
            let content = found["matches"][0]["content"].as_str().unwrap();
            assert_eq!(refs_in(content), [format!("ref=e{n}")], "{content}");
            assert_eq!(entry.refs.len(), n + 1, "{content}");
        }
    }

    #[test]
    fn a_limit_shows_whole_rows_and_no_part_of_a_ref() {
        let rows = "- body [ref=e12]\n  - link \"Home\" [ref=e34]";
        let html = r#"<a href="/" data-connector-ref="e34">Home</a>"#;
        for max_chars in 0..rows.len() {
            let mut entry = DomEntry {
                snapshot: rows.into(),
                html: html.into(),
                ..Default::default()
            };
            let report = dom_report(&mut entry, true, max_chars, true);
            let shown = report["snapshot"].as_str().unwrap();
            assert!(["", "- body [ref=e12]"].contains(&shown), "{shown}");
            let shown = report["html"].as_str().unwrap();
            assert!(html.starts_with(shown) && !shown.ends_with("e3"), "{shown}");
        }
        // The page has cut long HTML before, perhaps in a mark.
        let (html, _) = html.split_once("4\"").unwrap();
        let mut entry = DomEntry {
            html: html.into(),
            text_content: "Home ref=e34".into(),
            ..Default::default()
        };
        let report = dom_report(&mut entry, true, usize::MAX, true);
        let shown = report["html"].as_str().unwrap();
        assert_eq!(shown, r#"<a href="/" data-connector-ref="e"#);
        assert_eq!(report["text_content"], "Home ref=e34", "is whole");
    }

    #[test]
    fn styles_filter_encodes_each_property_as_a_js_string() {
        let props = vec!["color".to_string(), "x');alert(1);('".to_string()];
        let js = styles_filter_js(Some(&props));
        let list = js
            .strip_prefix("const filter = ")
            .and_then(|rest| rest.strip_suffix(';'))
            .unwrap();
        let decoded: Vec<String> = serde_json::from_str(list).unwrap();
        assert_eq!(decoded, props);
        assert_eq!(styles_filter_js(None), "const filter = null;");
    }
}
