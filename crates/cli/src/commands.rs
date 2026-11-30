//! CLI command implementations.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use connector_client::discovery::{ConnectorInstance, ResolvedConnection};
use connector_client::ConnectorClient;
use serde_json::{json, Value};

use crate::snapshot::{build_resolve_and_act_script, js_string, RefMap, SnapshotRefs};

static WINDOW_ID: OnceLock<String> = OnceLock::new();

pub fn set_window_id(window_id: String) {
    let _ = WINDOW_ID.set(window_id);
}

fn window_id() -> &'static str {
    WINDOW_ID.get().map(String::as_str).unwrap_or("main")
}

/// Wire command for `execute_js` with a page-side deadline. The default is
/// omitted so older plugins see an unchanged request.
fn execute_js_command(script: &str, page_timeout_ms: u64) -> Value {
    let mut command = json!({ "type": "execute_js", "script": script, "window_id": window_id() });
    if page_timeout_ms != connector_client::DEFAULT_EVAL_TIMEOUT_MS {
        command["timeout_ms"] = json!(page_timeout_ms);
    }
    command
}

/// `exec_js` for a connector-built script that only reads (`get ...`): an
/// unknown outcome (no bridge yet, page reloading) quarantines nothing.
async fn exec_read_js(
    client: &ConnectorClient,
    script: &str,
    page_timeout_ms: u64,
) -> Result<Value, String> {
    let mut command = execute_js_command(script, page_timeout_ms);
    command["read_only"] = json!(true);
    client
        .send_with_timeout(
            command,
            connector_client::eval_client_timeout_ms(Some(page_timeout_ms)),
        )
        .await
}

/// Execute JS in the webview via the connector. `page_timeout_ms` is the
/// plugin's deadline; the client waits a little longer so the plugin's typed
/// timeout (with its requestId) arrives instead of a bare client timeout.
async fn exec_js(
    client: &ConnectorClient,
    script: &str,
    page_timeout_ms: u64,
) -> Result<Value, String> {
    client
        .send_with_timeout(
            execute_js_command(script, page_timeout_ms),
            connector_client::eval_client_timeout_ms(Some(page_timeout_ms)),
        )
        .await
}

/// Take a DOM snapshot and return the ref map.
#[allow(clippy::too_many_arguments)]
pub async fn snapshot(
    client: &ConnectorClient,
    interactive: bool,
    compact: bool,
    max_depth: usize,
    max_elements: usize,
    selector: Option<String>,
    mode: Option<String>,
    react_enrich: bool,
    follow_portals: bool,
    max_tokens: usize,
    no_split: bool,
) -> Result<SnapshotRefs, String> {
    let snapshot_mode = mode.unwrap_or_else(|| {
        if interactive {
            "ai".to_string()
        } else {
            "accessibility".to_string()
        }
    });
    let mut cmd = json!({
        "type": "dom_snapshot",
        "mode": snapshot_mode,
        "max_depth": max_depth as u64,
        "max_elements": max_elements as u64,
        "max_tokens": max_tokens as u64,
        "no_split": no_split,
        "react_enrich": react_enrich,
        "follow_portals": follow_portals,
        "window_id": window_id(),
    });
    if let Some(selector) = selector {
        cmd["selector"] = json!(selector);
    }
    let result = client.send_with_timeout(cmd, 30_000).await?;

    let mut snapshot_text = result
        .get("snapshot")
        .and_then(|v| v.as_str())
        .unwrap_or("(no snapshot)")
        .to_string();

    if compact {
        snapshot_text = snapshot_text
            .lines()
            .filter(|line| line.contains("ref=") || line.contains('"') || line.contains("subtree:"))
            .collect::<Vec<_>>()
            .join("\n");
    }

    println!("{snapshot_text}");

    // Print subtree info if split occurred
    if let Some(meta) = result.get("meta") {
        if meta.get("split").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(sid) = meta.get("snapshotId").and_then(|v| v.as_str()) {
                eprintln!("\nSnapshot {sid}");
            }
            if let Some(files) = meta.get("subtreeFiles").and_then(|v| v.as_array()) {
                for f in files {
                    let label = f.get("label").and_then(|v| v.as_str()).unwrap_or("?");
                    let tokens = f
                        .get("estimatedTokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let path = f.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    eprintln!("  {} ({} tokens) -> {}", label, tokens, path);
                }
            }
        }
    }

    let inline_refs: RefMap = result
        .get("refs")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let inline_count = inline_refs.len();
    // A split snapshot only inlines the refs it shows; the full map is written
    // next to the subtree files. Cache all of them so refs read from a subtree
    // file work with click/fill too.
    let all_refs = result
        .pointer("/meta/allRefsPath")
        .and_then(|v| v.as_str())
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|data| serde_json::from_str::<RefMap>(&data).ok());
    let refs = merge_snapshot_refs(inline_refs, all_refs);
    eprintln!(
        "\n{}",
        ref_count_summary(&snapshot_mode, inline_count, refs.len())
    );

    let snapshot_id = result
        .pointer("/meta/snapshotId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    Ok(SnapshotRefs {
        refs,
        snapshot_id,
        snapshot_mode,
    })
}

fn merge_snapshot_refs(inline: RefMap, all: Option<RefMap>) -> RefMap {
    match all {
        Some(mut all) => {
            all.extend(inline);
            all
        }
        None => inline,
    }
}

fn ref_count_summary(mode: &str, inline: usize, total: usize) -> String {
    if total == 0 && mode != "ai" {
        // Only ai snapshots assign @eN refs; "0 refs captured" read like a failure.
        return format!(
            "No @eN refs: {mode} snapshots do not assign refs (use `snapshot -i` for clickable refs; earlier cached refs were cleared)"
        );
    }
    if total > inline {
        format!(
            "{total} refs captured ({inline} inline, {} in subtree files)",
            total - inline
        )
    } else {
        format!("{total} refs captured")
    }
}

/// List recent snapshot sessions from the app snapshot directory.
pub fn snapshots_list(instance: Option<&ConnectorInstance>) -> Result<(), String> {
    let dir = snapshots_dir(instance);
    if !dir.exists() {
        println!("No snapshots found");
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.metadata().ok().and_then(|m| m.modified().ok())));
    for entry in entries.iter().take(10) {
        let name = entry.file_name();
        let meta_path = entry.path().join("meta.json");
        if let Ok(meta_str) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_str) {
                let files = meta
                    .get("files")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                println!("{} -- {} subtree files", name.to_string_lossy(), files);
            }
        }
    }
    Ok(())
}

/// Read a subtree file from a snapshot session.
pub fn snapshots_read(
    instance: Option<&ConnectorInstance>,
    uuid: &str,
    file: Option<&str>,
) -> Result<(), String> {
    let dir = snapshots_dir(instance).join(uuid);
    if !dir.exists() {
        return Err(format!("Snapshot {uuid} not found"));
    }
    let target = file.unwrap_or("layout.txt");
    let path = dir.join(target);
    // Canonical path verification (prevent traversal)
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("File not found: {e}"))?;
    let canonical_dir = dir.canonicalize().map_err(|e| e.to_string())?;
    if !canonical.starts_with(&canonical_dir) {
        return Err("Invalid path".to_string());
    }
    let content = std::fs::read_to_string(canonical).map_err(|e| e.to_string())?;
    println!("{content}");
    Ok(())
}

fn snapshots_dir(instance: Option<&ConnectorInstance>) -> PathBuf {
    instance
        .map(ConnectorInstance::snapshots_dir)
        .unwrap_or_else(|| {
            std::env::temp_dir()
                .join(format!("tauri-connector-{}", std::process::id()))
                .join("snapshots")
        })
}

/// Click an element by ref or selector.
pub async fn click(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        r#"
      const rect = el.getBoundingClientRect();
      el.click();
      return { action: 'click', tag: el.tagName.toLowerCase(), x: rect.x + rect.width/2, y: rect.y + rect.height/2 };
    "#,
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Double-click an element.
pub async fn dblclick(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        r#"
      el.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
      return { action: 'dblclick', tag: el.tagName.toLowerCase() };
    "#,
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Hover over an element.
pub async fn hover(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        r#"
      el.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true }));
      el.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
      const rect = el.getBoundingClientRect();
      return { action: 'hover', tag: el.tagName.toLowerCase(), x: rect.x + rect.width/2, y: rect.y + rect.height/2 };
    "#,
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Drag an element to a target (`@ref`, CSS selector or "x,y"). Runs the
/// plugin's drag so the CLI and MCP dispatch the same event sequence.
pub async fn drag(
    client: &ConnectorClient,
    refs: &RefMap,
    source: &str,
    target: &str,
    steps: u32,
    duration_ms: u32,
    drag_strategy: &str,
) -> Result<(), String> {
    let point = target
        .split_once(',')
        .and_then(|(x, y)| Some((x.trim().parse::<f64>().ok()?, y.trim().parse::<f64>().ok()?)));
    let build = |resolve: &dyn Fn(&str) -> Result<String, String>| -> Result<Value, String> {
        let mut cmd = json!({
            "type": "interact",
            "action": "drag",
            "selector": resolve(source)?,
            "steps": steps.max(1),
            "duration_ms": duration_ms,
            "drag_strategy": drag_strategy,
            "window_id": window_id(),
        });
        match point {
            Some((x, y)) => {
                cmd["target_x"] = json!(x);
                cmd["target_y"] = json!(y);
            }
            None => cmd["target_selector"] = json!(resolve(target)?),
        }
        Ok(cmd)
    };
    let timeout = duration_ms as u64 + 15_000;
    print_json_result(send_with_ref_fallback(client, refs, build, timeout).await)
}

/// Sends a command built from the raw targets, so the plugin resolves
/// `@refs` from its own snapshot cache. When the plugin has no matching ref
/// (a refusal before anything is dispatched), retries once with the
/// selectors from the CLI's local ref cache.
async fn send_with_ref_fallback(
    client: &ConnectorClient,
    refs: &RefMap,
    build: impl Fn(&dyn Fn(&str) -> Result<String, String>) -> Result<Value, String>,
    timeout_ms: u64,
) -> Result<Value, String> {
    let raw = build(&|target: &str| Ok(target.to_string()))?;
    let local = build(&|target: &str| resolve_to_selector(target, refs)).ok();
    let result = client.send_with_timeout(raw.clone(), timeout_ms).await;
    match (&result, local) {
        (Err(error), Some(local)) if local != raw && is_pre_dispatch_ref_miss(error) => {
            client.send_with_timeout(local, timeout_ms).await
        }
        _ => result,
    }
}

/// True for the plugin's ref-resolution refusals, which happen before any
/// event is dispatched and are therefore safe to retry.
fn is_pre_dispatch_ref_miss(error: &str) -> bool {
    if error.contains("No snapshot refs cached") || error.contains("Could not resolve ref=") {
        return true;
    }
    serde_json::from_str::<Value>(error)
        .ok()
        .and_then(|value| {
            let outcome = value.get("outcome")?;
            let code = outcome.pointer("/error/code")?.as_str()?;
            let execution = outcome.get("execution")?.as_str()?;
            Some(code == "stale_ref" && execution == "not_dispatched")
        })
        .unwrap_or(false)
}

/// Fill, type or press through the plugin's input helper: it focuses the
/// target, waits for focus-driven editors such as Monaco to settle and uses
/// the native value setter plus input/change events for form fields.
async fn keyboard_input(
    client: &ConnectorClient,
    refs: &RefMap,
    action: &str,
    target: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
) -> Result<(), String> {
    let build = |resolve: &dyn Fn(&str) -> Result<String, String>| -> Result<Value, String> {
        let mut cmd = json!({ "type": "keyboard", "action": action, "window_id": window_id() });
        if let Some(target) = target {
            cmd["selector"] = json!(resolve(target)?);
        }
        if let Some(text) = text {
            cmd["text"] = json!(text);
        }
        if let Some(key) = key {
            cmd["key"] = json!(key);
        }
        Ok(cmd)
    };
    print_json_result(send_with_ref_fallback(client, refs, build, 30_000).await)
}

/// Resolve a @ref or CSS selector to a CSS selector string.
fn resolve_to_selector(target: &str, refs: &RefMap) -> Result<String, String> {
    match crate::snapshot::parse_ref(target) {
        Some(ref_id) => {
            let entry = refs
                .get(&ref_id)
                .ok_or_else(|| format!("Unknown ref: {ref_id}. Run snapshot first."))?;
            Ok(entry.selector.clone())
        }
        None => Ok(target.to_string()),
    }
}

/// Focus an element.
pub async fn focus(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        "el.focus(); return { action: 'focus', tag: el.tagName.toLowerCase() };",
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Replace an input's value through the native setter with input/change
/// events, the path React-controlled fields observe.
pub async fn fill(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
    value: &str,
) -> Result<(), String> {
    keyboard_input(client, refs, "fill", Some(target), Some(value), None).await
}

/// Type text into a field, contenteditable or Monaco editor.
pub async fn type_text(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
    text: &str,
) -> Result<(), String> {
    keyboard_input(client, refs, "type", Some(target), Some(text), None).await
}

/// Check a checkbox.
pub async fn check(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        "if (!el.checked) el.click(); return { action: 'check', checked: el.checked };",
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Uncheck a checkbox.
pub async fn uncheck(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        "if (el.checked) el.click(); return { action: 'uncheck', checked: el.checked };",
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Select option(s) in a <select> element.
pub async fn select(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
    values: &[String],
) -> Result<(), String> {
    let vals_json = serde_json::to_string(values).unwrap_or_else(|_| "[]".to_string());
    let action = format!(
        r#"
      const vals = {vals_json};
      const options = el.querySelectorAll('option');
      let matched = [];
      options.forEach(opt => {{
        if (vals.includes(opt.value) || vals.includes(opt.textContent.trim())) {{
          opt.selected = true;
          matched.push(opt.value);
        }}
      }});
      el.dispatchEvent(new Event('change', {{ bubbles: true }}));
      return {{ action: 'select', matched }};
    "#
    );
    let script = build_resolve_and_act_script(target, refs, &action);
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Scroll the page or an element.
pub async fn scroll(
    client: &ConnectorClient,
    refs: &RefMap,
    direction: &str,
    amount: i32,
    target: Option<&str>,
) -> Result<(), String> {
    let dx: i32 = match direction {
        "left" => -amount,
        "right" => amount,
        _ => 0,
    };
    let dy: i32 = match direction {
        "up" => -amount,
        "down" => amount,
        _ => 0,
    };

    let result = exec_js(
        client,
        &scroll_script(refs, direction, amount, dx, dy, target),
        30_000,
    )
    .await?;

    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Canonical copy lives in plugin/js/scroll.js; the two must stay identical.
const SCROLL_JS: &str = include_str!("scroll.js");

/// Script for `scroll`: with a target, scroll it or its nearest scrollable
/// ancestor; without one, the container under the viewport centre, the
/// focused or hovered element's container, then the document.
fn scroll_script(
    refs: &RefMap,
    direction: &str,
    amount: i32,
    dx: i32,
    dy: i32,
    target: Option<&str>,
) -> String {
    let report = format!(
        "return {{ action: 'scroll', direction: {}, amount: {amount}, ...__scroll }};",
        serde_json::to_string(direction).unwrap_or_default()
    );
    match target {
        Some(t) => build_resolve_and_act_script(
            t,
            refs,
            &format!("const __scroll = ({SCROLL_JS})(el, {dx}, {dy}); {report}"),
        ),
        None => {
            format!("(() => {{ const __scroll = ({SCROLL_JS})(null, {dx}, {dy}); {report} }})()")
        }
    }
}

/// Scroll an element into view.
pub async fn scroll_into_view(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
) -> Result<(), String> {
    let script = build_resolve_and_act_script(
        target,
        refs,
        "el.scrollIntoView({ behavior: 'smooth', block: 'center' }); return { action: 'scrollintoview', tag: el.tagName.toLowerCase() };",
    );
    let result = exec_js(client, &script, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Press a key or combo (Enter, Escape, Meta+z) on the focused element.
/// Unknown keys are refused by the plugin before anything is dispatched.
pub async fn press(client: &ConnectorClient, key: &str) -> Result<(), String> {
    keyboard_input(client, &RefMap::new(), "press", None, None, Some(key)).await
}

/// Get a property from an element or the page.
pub async fn get_prop(
    client: &ConnectorClient,
    refs: &RefMap,
    prop: &str,
    target: Option<&str>,
    extra: Option<&str>,
) -> Result<(), String> {
    match prop {
        "title" => {
            let result = exec_read_js(client, "document.title", 30_000).await?;
            println!("{}", result.as_str().unwrap_or(&result.to_string()));
            return Ok(());
        }
        "url" => {
            let result = exec_read_js(client, "location.href", 30_000).await?;
            println!("{}", result.as_str().unwrap_or(&result.to_string()));
            return Ok(());
        }
        "count" => {
            let Some(t) = target else {
                return Err("Usage: get count <selector>".to_string());
            };
            let selector = js_string(t);
            let result = exec_read_js(
                client,
                &format!("document.querySelectorAll({selector}).length"),
                30_000,
            )
            .await?;
            println!("{result}");
            return Ok(());
        }
        _ => {}
    }

    let Some(t) = target else {
        return Err(
            "Usage: get <text|html|value|attr|box|styles> <@ref|selector> [attr-name]".to_string(),
        );
    };

    let action_js = match prop {
        "text" => "return el.textContent.trim();".to_string(),
        "html" => "return el.innerHTML;".to_string(),
        "value" => r#"return el.value || el.getAttribute("aria-valuenow") || "";"#.to_string(),
        "box" => "const r = el.getBoundingClientRect(); return { x: r.x, y: r.y, width: r.width, height: r.height };".to_string(),
        "styles" => "const cs = getComputedStyle(el); const s = {}; for (let i = 0; i < cs.length; i++) { s[cs[i]] = cs.getPropertyValue(cs[i]); } return s;".to_string(),
        "attr" => {
            let attr = extra.unwrap_or("");
            format!("return el.getAttribute({});", js_string(attr))
        }
        _ => return Err(format!("Unknown property: {prop}")),
    };

    let script = build_resolve_and_act_script(t, refs, &action_js);
    let result = exec_read_js(client, &script, 30_000).await?;

    match &result {
        Value::String(s) => println!("{s}"),
        _ => println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        ),
    }
    Ok(())
}

/// Wait for an element or text.
#[allow(clippy::too_many_arguments)]
pub async fn wait(
    client: &ConnectorClient,
    selector: Option<&str>,
    text: Option<&str>,
    url: Option<&str>,
    load_state: Option<&str>,
    function: Option<&str>,
    selector_state: Option<&str>,
    timeout_ms: u64,
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "wait_for",
        "timeout": timeout_ms,
        "window_id": window_id(),
    });
    if let Some(s) = selector {
        cmd["selector"] = json!(s);
    }
    if let Some(t) = text {
        cmd["text"] = json!(t);
    }
    if let Some(url) = url {
        cmd["url"] = json!(url);
    }
    if let Some(load_state) = load_state {
        cmd["load_state"] = json!(load_state);
    }
    if let Some(function) = function {
        cmd["function"] = json!(function);
    }
    if let Some(selector_state) = selector_state {
        cmd["state"] = json!(selector_state);
    }
    let result = client
        .send_with_timeout(cmd, timeout_ms + 5000)
        .await
        .map_err(page_silent_hint)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Find by semantic locator and optionally act on the match.
#[allow(clippy::too_many_arguments)]
pub async fn locator(
    client: &ConnectorClient,
    role: Option<&str>,
    text: Option<&str>,
    label: Option<&str>,
    placeholder: Option<&str>,
    alt: Option<&str>,
    title: Option<&str>,
    test_id: Option<&str>,
    name: Option<&str>,
    exact: bool,
    first: bool,
    last: bool,
    nth: Option<usize>,
    action: Option<&str>,
    value: Option<&str>,
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "locator",
        "window_id": window_id(),
        "exact": exact,
        "first": first,
        "last": last,
    });
    for (key, value) in [
        ("role", role),
        ("text", text),
        ("label", label),
        ("placeholder", placeholder),
        ("alt", alt),
        ("title", title),
        ("test_id", test_id),
        ("name", name),
        ("action", action),
        ("value", value),
    ] {
        if let Some(value) = value {
            cmd[key] = json!(value);
        }
    }
    if let Some(nth) = nth {
        cmd["nth"] = json!(nth);
    }
    print_json_result(client.send_with_timeout(cmd, 30_000).await)
}

/// Evaluate arbitrary JavaScript.
pub async fn eval_js(
    client: &ConnectorClient,
    script: &str,
    timeout_ms: Option<u64>,
) -> Result<(), String> {
    if script.trim().is_empty() {
        return Err("eval needs a script, e.g. tauri-connector eval 'document.title'".into());
    }
    let page_timeout = timeout_ms.unwrap_or(connector_client::DEFAULT_EVAL_TIMEOUT_MS);
    let result = exec_js(client, script, page_timeout)
        .await
        .map_err(page_silent_hint)?;
    match &result {
        Value::String(s) => println!("{s}"),
        _ => println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        ),
    }
    Ok(())
}

/// Read console logs.
pub async fn logs(
    client: &ConnectorClient,
    lines: usize,
    filter: Option<&str>,
    level: Option<&str>,
    pattern: Option<&str>,
) -> Result<(), String> {
    let mut cmd = json!({ "type": "console_logs", "lines": lines, "window_id": window_id() });
    if let Some(f) = filter {
        cmd["filter"] = json!(f);
    }
    if let Some(l) = level {
        cmd["level"] = json!(l);
    }
    if let Some(p) = pattern {
        cmd["pattern"] = json!(p);
    }

    let result = client.send(cmd).await?;
    if let Some(logs) = result.get("logs").and_then(|v| v.as_array()) {
        for entry in logs {
            let ts = entry.get("timestamp").and_then(|v| v.as_u64()).unwrap_or(0);
            let lvl = entry.get("level").and_then(|v| v.as_str()).unwrap_or("LOG");
            let msg = entry.get("message").and_then(|v| v.as_str()).unwrap_or("");
            println!(
                "{} {:<5} {msg}",
                format_log_time(ts, &chrono::Local),
                lvl.to_uppercase()
            );
        }
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        );
    }
    Ok(())
}

/// Console timestamps are epoch milliseconds; print them in the caller's local
/// time with the UTC offset so they line up with app and system logs.
fn format_log_time<Tz: chrono::TimeZone>(ms: u64, zone: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match chrono::DateTime::from_timestamp_millis(ms as i64) {
        Some(utc) => utc
            .with_timezone(zone)
            .format("%H:%M:%S%.3f %:z")
            .to_string(),
        None => format!("{ms}ms"),
    }
}

/// Get app backend state.
pub async fn state(client: &ConnectorClient) -> Result<(), String> {
    let result = client.send(json!({ "type": "backend_state" })).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Show bridge connection status.
pub async fn bridge_status(client: &ConnectorClient) -> Result<(), String> {
    let result = client.send(json!({ "type": "bridge_status" })).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// List app windows.
pub async fn windows(client: &ConnectorClient) -> Result<(), String> {
    let result = client.send(json!({ "type": "window_list" })).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// A page that never answered is often a background or screen-locked
/// window; say so and name the native remedy.
pub(crate) fn page_silent_hint(error: String) -> String {
    if error.contains("WS bridge timeout") || error.contains("render_frame_timeout") {
        format!(
            "{error}\n\nhint: the page did not answer. A background, minimized, covered or screen-locked window may stop running page code; run `tauri-connector windows focus` (or pass --bring-to-front), then `tauri-connector resources release --all` if the window was quarantined, and retry"
        )
    } else {
        error
    }
}

fn window_focus_error(error: String) -> String {
    if error.contains("unknown variant") || error.contains("window_focus") {
        format!(
            "{error}\n\nhint: window focus needs tauri-plugin-connector 0.17.4 or newer in the app"
        )
    } else {
        error
    }
}

/// `windows focus`: natively unminimize, show and focus the window.
pub async fn window_focus(client: &ConnectorClient) -> Result<(), String> {
    let result = client
        .send(json!({ "type": "window_focus", "window_id": window_id() }))
        .await
        .map_err(window_focus_error)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// `--bring-to-front` on eval/wait: focus the window before the command.
pub async fn focus_window(client: &ConnectorClient) -> Result<(), String> {
    client
        .send(json!({ "type": "window_focus", "window_id": window_id() }))
        .await
        .map(|_| ())
        .map_err(window_focus_error)
}

/// Take a screenshot and save to file.
#[allow(clippy::too_many_arguments)]
pub async fn screenshot(
    client: &ConnectorClient,
    output: Option<&str>,
    selector: Option<&str>,
    format: &str,
    quality: u8,
    max_width: Option<u32>,
    overwrite: bool,
    output_dir: Option<&Path>,
    name_hint: Option<&str>,
    annotate: bool,
    instance: Option<&ConnectorInstance>,
    resolved: &ResolvedConnection,
) -> Result<(), String> {
    // A plain full-window screenshot uses the protected pipeline (viewport
    // crop, captureSource/viewport/geometry metadata) so it matches
    // `--source auto` and MCP. Selector/annotate captures and hosts that
    // cannot serve it (no token, older plugin, missing backend) keep the
    // legacy renderer.
    let mut rich_warning = None;
    if selector.is_none() && !annotate {
        let mut args = json!({
            "windowId": window_id(),
            "source": "auto",
            "format": format,
            "quality": quality,
            "includeImage": true,
        });
        if let Some(w) = max_width {
            args["maxWidth"] = json!(w);
        }
        // git-strata #8 / R2: a reload or dialog landing mid-capture is
        // captured again (bounded) instead of falling back to the legacy
        // renderer, which could return the stale frame.
        match capture_screenshot(client, &args, Some(resolved)).await {
            Ok(report) => {
                return finish_default_screenshot(
                    report, output, format, overwrite, output_dir, name_hint, instance, resolved,
                );
            }
            Err(error) => match default_capture_fallback(&error) {
                Some(code) => {
                    rich_warning = Some(json!({
                        "code": "legacy_renderer",
                        "message": format!("protected capture unavailable ({code}); used the legacy renderer"),
                    }))
                }
                None => return Err(error),
            },
        }
    }
    let mut cmd = json!({
        "type": "screenshot",
        "format": format,
        "quality": quality,
        "window_id": window_id(),
    });
    if let Some(w) = max_width {
        cmd["max_width"] = json!(w);
    }
    if let Some(selector) = selector {
        cmd["selector"] = json!(selector);
    }
    if annotate {
        cmd["annotate"] = json!(true);
    }
    let result = client.send_with_timeout(cmd, 60_000).await?;

    let base64_data = result
        .get("base64")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "No base64 data in screenshot response".to_string())?;

    let bytes = b64_decode(base64_data)?;
    let target =
        resolve_screenshot_path(output, output_dir, format, name_hint, selector, instance)?;
    let artifact = write_screenshot_artifact(&target, &bytes, overwrite)?;

    let width = result.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
    let height = result.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
    let capture_kind = if selector.is_some() {
        "element"
    } else {
        "full"
    };
    let created_at = now_ms();
    let artifact_id = format!(
        "shot_{}",
        artifact
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("screenshot")
    );
    let metadata = json!({
        "artifactId": artifact_id.clone(),
        "id": artifact_id,
        "kind": "screenshot",
        "captureKind": capture_kind,
        "path": artifact.path.to_string_lossy(),
        "requestedPath": artifact.requested_path.to_string_lossy(),
        "resolvedFromCollision": artifact.resolved_from_collision,
        "overwrote": artifact.overwrote,
        "sha256": sha256_hex(&bytes),
        "bytes": bytes.len(),
        "width": width,
        "height": height,
        "format": format,
        "createdAt": created_at,
        "createdAtMs": created_at,
        "source": if selector.is_some() { "selector" } else { "full_window" },
        "selector": selector,
        "windowId": window_id(),
        "annotated": result.get("annotated").cloned().unwrap_or(Value::Bool(false)),
        "annotations": result.get("annotations").cloned().unwrap_or(Value::Null),
        "snapshotId": result.get("snapshotId").cloned().or_else(|| latest_ref_cache_snapshot_id(resolved)).unwrap_or(Value::Null),
        "refsPath": result.get("refsPath").cloned().or_else(|| latest_ref_cache_path(resolved)).unwrap_or(Value::Null),
        "rectCssPx": result.get("rectCssPx").cloned().unwrap_or(Value::Null),
        "devicePixelRatio": result.get("devicePixelRatio").cloned().unwrap_or(Value::Null),
        "captureSource": result.get("captureSource").cloned().unwrap_or(Value::Null),
        "fallback": result.get("fallback").cloned().unwrap_or(Value::Null),
        "viewportCrop": result.get("viewportCrop").cloned().unwrap_or(Value::Null),
    });
    append_cli_artifact_manifest(instance, &metadata)?;
    let size_kb = bytes.len() / 1024;
    if artifact.resolved_from_collision {
        eprintln!(
            "Requested path existed; saved unique screenshot to {}",
            artifact.path.display()
        );
    }
    let mut warnings = result.get("warnings").cloned().unwrap_or(Value::Null);
    if let Some(warning) = rich_warning {
        match warnings.as_array_mut() {
            Some(list) => list.push(warning),
            None => warnings = json!([warning]),
        }
    }
    for message in screenshot_warning_messages(&warnings) {
        eprintln!("warning: {message}");
    }
    if let Some(note) = screenshot_fallback_note(result.get("fallback")) {
        eprintln!("note: {note}");
    }
    let mut out = json!({
            "path": artifact.path,
            "exportedPath": artifact.path,
            "warnings": warnings,
            "requestedPath": artifact.requested_path,
            "resolvedFromCollision": artifact.resolved_from_collision,
            "overwrote": artifact.overwrote,
        "sha256": metadata.get("sha256").cloned().unwrap_or(Value::Null),
            "width": width,
            "height": height,
            "sizeKb": size_kb,
            "artifact": metadata,
    });
    ensure_viewport_crop(&mut out);
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    Ok(())
}

/// Capture attempts for a read-only screenshot whose page changed, reloaded
/// or dropped the connection under it.
const SCREENSHOT_ATTEMPTS: u32 = 3;

/// The error code of a CLI-visible error string: a JSON report's `code`
/// (optionally after `Error: `, or nested under `error`) or the prefix
/// before the first `:`.
fn error_code(error: &str) -> String {
    let parsed = serde_json::from_str::<Value>(error.trim_start_matches("Error: ")).ok();
    parsed
        .as_ref()
        .and_then(|v| {
            v.get("code")
                .or_else(|| v.pointer("/error/code"))
                .and_then(Value::as_str)
                .or_else(|| {
                    v.get("error")
                        .and_then(Value::as_str)
                        .map(|e| e.split(':').next().unwrap_or(""))
                })
        })
        .map(str::to_string)
        .unwrap_or_else(|| error.split(':').next().unwrap_or("").trim().to_string())
}

#[derive(Debug, PartialEq)]
enum ScreenshotRetry {
    /// The page changed or is navigating: capture again on this connection.
    Page,
    /// The connection dropped mid-capture: reconnect, then capture again.
    Reconnect,
}

/// A screenshot has no side effects, so these failures are retried instead
/// of reported (Inter: `outcome_unknown "Connection closed"` during reload).
fn screenshot_retry(error: &str) -> Option<ScreenshotRetry> {
    match error_code(error).as_str() {
        "capture_context_changed" | "page_navigating" | "page_not_ready" => {
            Some(ScreenshotRetry::Page)
        }
        // A 0.17.6 plugin refuses a navigating document at once.
        "not_dispatched" if error.contains("document is navigating") => Some(ScreenshotRetry::Page),
        "outcome_unknown"
            if error.contains("Connection closed") || error.contains("Disconnected") =>
        {
            Some(ScreenshotRetry::Reconnect)
        }
        "outcome_unknown" if error.to_ascii_lowercase().contains("channel closed") => {
            Some(ScreenshotRetry::Page)
        }
        _ => None,
    }
}

/// The error left after the retries: a navigation-shaped failure is a
/// retryable `page_navigating`, never `outcome_unknown` (nothing was written).
fn settle_screenshot_error(error: String, attempts: u32) -> String {
    match screenshot_retry(&error) {
        Some(_) if error_code(&error) != "capture_context_changed" => json!({
            "code": "page_navigating",
            "message": format!("the page kept reloading or the connection dropped across {attempts} screenshot attempts ({error}); a screenshot has no side effects, so retry once the page settles"),
            "stage": "screenshot",
            "retryableBeforeDispatch": true,
        })
        .to_string(),
        _ => error,
    }
}

/// `webview_screenshot` with a bounded retry for page changes, reloads and
/// dropped connections. A reconnect re-verifies the same app instance.
pub(crate) async fn capture_screenshot(
    client: &ConnectorClient,
    args: &Value,
    resolved: Option<&ResolvedConnection>,
) -> Result<Value, String> {
    let mut fresh: Option<ConnectorClient> = None;
    let mut attempt = 1;
    loop {
        let current = fresh.as_ref().unwrap_or(client);
        let error = match current.inspect("webview_screenshot", args).await {
            Ok(report) => return Ok(report),
            Err(error) => error,
        };
        let Some(kind) = screenshot_retry(&error).filter(|_| attempt < SCREENSHOT_ATTEMPTS) else {
            return Err(settle_screenshot_error(error, attempt));
        };
        attempt += 1;
        tokio::time::sleep(std::time::Duration::from_millis(300 * u64::from(attempt))).await;
        let reconnect_to =
            resolved.filter(|_| kind == ScreenshotRetry::Reconnect && !current.is_connected());
        if let Some(resolved) = reconnect_to {
            let mut replacement = ConnectorClient::new();
            if let Some(identity) = &resolved.identity {
                replacement.bind_instance(&identity.app_instance_id)?;
            }
            if replacement
                .connect(&resolved.host, resolved.port)
                .await
                .is_ok()
            {
                fresh = Some(replacement);
            }
        }
    }
}

/// Whether a failed protected default capture should fall back to the legacy
/// renderer. Hidden windows and other definite capture failures are reported
/// as-is: the legacy renderer cannot see a page that renders no frames either.
fn default_capture_fallback(error: &str) -> Option<String> {
    let code = serde_json::from_str::<Value>(error.trim_start_matches("Error: "))
        .ok()
        .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| error.split(':').next().unwrap_or("").trim().to_string());
    // Errors about the current page or a contended/uncertain command, not
    // the pipeline: the legacy renderer would not do better, could capture a
    // stale frame, and must not run a second page script. The code can sit
    // behind a prefix ("Screenshot failed: not_dispatched: window_not_visible: ...").
    if NO_LEGACY_FALLBACK
        .iter()
        .any(|page_code| code == *page_code || error.contains(page_code))
    {
        return None;
    }
    match code.as_str() {
        "" => Some("unknown".into()),
        _ => Some(code),
    }
}

const NO_LEGACY_FALLBACK: [&str; 11] = [
    "screen_locked",
    "window_not_visible",
    "bridge_not_connected",
    "document is navigating",
    "capture_context_changed",
    "page_navigating",
    "page_not_ready",
    "page_loading",
    "resource_busy",
    "outcome_unknown",
    "quarantined",
];

#[allow(clippy::too_many_arguments)]
fn finish_default_screenshot(
    mut report: Value,
    output: Option<&str>,
    format: &str,
    overwrite: bool,
    output_dir: Option<&Path>,
    name_hint: Option<&str>,
    instance: Option<&ConnectorInstance>,
    resolved: &ResolvedConnection,
) -> Result<(), String> {
    let encoded = report
        .get("base64")
        .and_then(Value::as_str)
        .ok_or("No base64 data in screenshot response")?;
    let bytes = b64_decode(encoded)?;
    if let Some(object) = report.as_object_mut() {
        object.remove("base64");
    }
    let target = resolve_screenshot_path(output, output_dir, format, name_hint, None, instance)?;
    let artifact = write_screenshot_artifact(&target, &bytes, overwrite)?;
    let width = report["image"]["widthPx"].as_u64().unwrap_or(0);
    let height = report["image"]["heightPx"].as_u64().unwrap_or(0);
    let metadata = screenshot_artifact(&report, &artifact, &bytes, format, Some(resolved));
    append_cli_artifact_manifest(instance, &metadata)?;
    if artifact.resolved_from_collision {
        eprintln!(
            "Requested path existed; saved unique screenshot to {}",
            artifact.path.display()
        );
    }
    let warnings = report.get("warnings").cloned().unwrap_or(json!([]));
    for message in screenshot_warning_messages(&warnings) {
        eprintln!("warning: {message}");
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&default_screenshot_output(
            report, &artifact, &metadata, &bytes, width, height, warnings
        ))
        .unwrap_or_default()
    );
    Ok(())
}

/// The `artifact` descriptor of a screenshot file the CLI wrote, identical
/// for the default capture and `--source`/`--target`/`--bring-to-front`
/// (0.17.8: the latter printed a smaller object whose `artifactId` was the
/// plugin's protected id). `artifactId` is always `shot_<file stem>`, the id
/// recorded in the CLI artifact manifest; the plugin's in-memory capture id
/// is `protectedArtifactId` (and the top-level `artifactId`).
pub(crate) fn screenshot_artifact(
    report: &Value,
    artifact: &ArtifactWrite,
    bytes: &[u8],
    format: &str,
    resolved: Option<&ResolvedConnection>,
) -> Value {
    let created_at = now_ms();
    let artifact_id = format!(
        "shot_{}",
        artifact
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("screenshot")
    );
    json!({
        "artifactId": artifact_id.clone(),
        "id": artifact_id,
        "kind": "screenshot",
        "captureKind": "full",
        "path": artifact.path.to_string_lossy(),
        "requestedPath": artifact.requested_path.to_string_lossy(),
        "resolvedFromCollision": artifact.resolved_from_collision,
        "overwrote": artifact.overwrote,
        "sha256": sha256_hex(bytes),
        "bytes": bytes.len(),
        "width": report["image"]["widthPx"].as_u64().unwrap_or(0),
        "height": report["image"]["heightPx"].as_u64().unwrap_or(0),
        "format": format,
        "createdAt": created_at,
        "createdAtMs": created_at,
        "source": "viewport",
        "selector": Value::Null,
        "windowId": window_id(),
        "annotated": false,
        "annotations": Value::Null,
        "snapshotId": resolved.and_then(latest_ref_cache_snapshot_id).unwrap_or(Value::Null),
        "refsPath": resolved.and_then(latest_ref_cache_path).unwrap_or(Value::Null),
        "devicePixelRatio": report.pointer("/viewport/devicePixelRatio").cloned().unwrap_or(Value::Null),
        "captureSource": report.get("captureSource").cloned().unwrap_or(Value::Null),
        "protectedArtifactId": report.get("artifactId").cloned().unwrap_or(Value::Null),
        // 0.17.12: an over-budget capture (a maximized Retina window) is
        // downscaled; record by how much next to the file.
        "downscale": report.get("downscale").cloned().unwrap_or(Value::Null),
    })
}

/// Record a screenshot file written outside the default path in the CLI
/// artifact manifest, like the default path does.
pub(crate) fn record_screenshot_artifact(
    resolved: Option<&ResolvedConnection>,
    artifact: &Value,
) -> Result<(), String> {
    append_cli_artifact_manifest(resolved.and_then(|r| r.instance.as_ref()), artifact)
}

/// Legacy top-level fields first (path, width, height, sizeKb, sha256,
/// artifact, warnings) so existing parsers keep working, plus the protected
/// capture's captureSource/image/viewport/geometry/redaction/fallbacks.
fn default_screenshot_output(
    report: Value,
    artifact: &ArtifactWrite,
    metadata: &Value,
    bytes: &[u8],
    width: u64,
    height: u64,
    warnings: Value,
) -> Value {
    let mut out = json!({
        "path": artifact.path,
        "warnings": warnings,
        "requestedPath": artifact.requested_path,
        "resolvedFromCollision": artifact.resolved_from_collision,
        "overwrote": artifact.overwrote,
        "sha256": metadata["sha256"].clone(),
        "width": width,
        "height": height,
        "sizeKb": bytes.len() / 1024,
        "artifact": metadata,
    });
    out["exportedPath"] = json!(artifact.path);
    merge_capture_report(&mut out, &report);
    ensure_viewport_crop(&mut out);
    out
}

/// R2: `viewportCrop` sits at the top level of every screenshot output. A
/// plugin that predates per-source reports gets one derived from
/// `geometry.cropPx`, else `{basis:"not_reported"}`.
pub(crate) fn ensure_viewport_crop(out: &mut Value) {
    let reported = out
        .get("viewportCrop")
        .filter(|v| v.is_object())
        .or_else(|| {
            out.pointer("/artifact/viewportCrop")
                .filter(|v| v.is_object())
        })
        .cloned();
    let crop = reported.unwrap_or_else(|| {
        match out.pointer("/geometry/cropPx").and_then(Value::as_array) {
            Some(rect) if rect.len() == 4 => {
                let n = |i: usize| rect[i].as_f64().unwrap_or(0.0);
                let width = out["width"].as_f64().unwrap_or(n(2));
                json!({
                    "cropped": false,
                    "basis": "css_viewport",
                    "rectPx": {"x": n(0), "y": n(1), "width": n(2), "height": n(3)},
                    "windowPx": {"width": width.max(n(2)), "height": out["height"].as_f64().unwrap_or(n(3)).max(n(3))},
                })
            }
            _ => json!({"basis": "not_reported"}),
        }
    });
    out["viewportCrop"] = crop;
}

/// One screenshot output shape for every capture source (R2): the legacy
/// top-level fields (`path`, `sha256`, `width`, `height`, `sizeKb`,
/// `warnings`) plus every field of the plugin's capture report
/// (`artifactId`, `captureSource`, `sourceSelection`, `storage`,
/// `retainedUntil`, `capturedAt`, `image`, `viewport`, `geometry`, ...).
/// Existing output keys win; image bytes are never copied.
pub(crate) fn merge_capture_report(out: &mut Value, report: &Value) {
    let (Some(out), Some(report)) = (out.as_object_mut(), report.as_object()) else {
        return;
    };
    for (key, value) in report {
        if key != "base64" && !out.contains_key(key) {
            out.insert(key.clone(), value.clone());
        }
    }
}

/// `screenshot --source <s>` output in the same shape as the default path.
/// Without `--output` nothing is written, so `path` and `exportedPath` are
/// null and `sha256`/`sizeKb` describe the captured image in memory.
pub(crate) fn source_screenshot_output(
    report: Value,
    exported_path: Option<&str>,
    bytes: Option<&[u8]>,
    overwrote: bool,
    artifact: Option<Value>,
) -> Value {
    let dimension = |key: &str| report.pointer(&format!("/image/{key}")).cloned();
    let sha256 = bytes.map(sha256_hex);
    // `artifact` is the same descriptor the default path prints
    // (`screenshot_artifact`); null when nothing was written (no --output).
    let mut out = json!({
        "path": exported_path,
        "exportedPath": exported_path,
        "warnings": report.get("warnings").cloned().unwrap_or(json!([])),
        "requestedPath": exported_path,
        "resolvedFromCollision": false,
        "overwrote": overwrote,
        "sha256": sha256,
        "width": dimension("widthPx").unwrap_or(Value::Null),
        "height": dimension("heightPx").unwrap_or(Value::Null),
        "sizeKb": bytes.map(|b| b.len() / 1024),
        "artifact": artifact,
    });
    merge_capture_report(&mut out, &report);
    ensure_viewport_crop(&mut out);
    out
}

/// Describe a plugin-side capture retake, e.g. a uniform window capture that
/// was replaced by the WebView's own snapshot.
fn screenshot_fallback_note(fallback: Option<&Value>) -> Option<String> {
    let fallback = fallback.filter(|v| v.is_object())?;
    let text = |key: &str| fallback.get(key).and_then(Value::as_str).unwrap_or("?");
    let reason = text("reason");
    Some(match text("outcome") {
        "used" => format!(
            "{} capture was {reason}; used {} instead",
            text("from"),
            text("to")
        ),
        "also_uniform" => format!(
            "{} capture was {reason}; {} retake was also uniform",
            text("from"),
            text("to")
        ),
        _ => format!(
            "{} capture was {reason}; {} retake failed: {}",
            text("from"),
            text("to"),
            text("error")
        ),
    })
}

/// One line per plugin screenshot warning, e.g. `page_hidden: ...`.
pub(crate) fn screenshot_warning_messages(warnings: &Value) -> Vec<String> {
    warnings
        .as_array()
        .into_iter()
        .flatten()
        .map(|warning| {
            format!(
                "{}: {}",
                warning
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("warning"),
                warning.get("message").and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect()
}

pub(crate) struct ArtifactWrite {
    pub(crate) path: PathBuf,
    pub(crate) requested_path: PathBuf,
    pub(crate) resolved_from_collision: bool,
    pub(crate) overwrote: bool,
}

pub(crate) fn resolve_screenshot_path(
    output: Option<&str>,
    output_dir: Option<&Path>,
    format: &str,
    name_hint: Option<&str>,
    selector: Option<&str>,
    instance: Option<&ConnectorInstance>,
) -> Result<PathBuf, String> {
    if let Some(output) = output {
        let path = PathBuf::from(output);
        if path.extension().is_some() {
            return Ok(path);
        }
        return Ok(path.join(default_screenshot_name(
            format, name_hint, selector, instance,
        )));
    }

    let dir = output_dir.map(Path::to_path_buf).unwrap_or_else(|| {
        instance
            .and_then(|i| i.log_dir.clone())
            .unwrap_or_else(|| std::env::temp_dir().join("tauri-connector"))
            .join("artifacts")
            .join("screenshots")
    });
    Ok(dir.join(default_screenshot_name(
        format, name_hint, selector, instance,
    )))
}

fn default_screenshot_name(
    format: &str,
    name_hint: Option<&str>,
    selector: Option<&str>,
    instance: Option<&ConnectorInstance>,
) -> String {
    let created = now_ms();
    let app = instance
        .and_then(|i| i.app_name.as_deref().or(i.app_id.as_deref()))
        .map(slug)
        .unwrap_or_else(|| "app".to_string());
    let kind = if selector.is_some() {
        "element"
    } else {
        "full"
    };
    let hint = name_hint
        .or(selector)
        .map(slug)
        .unwrap_or_else(|| kind.to_string());
    let ext = match format {
        "jpeg" | "jpg" => "jpg",
        "webp" => "webp",
        _ => "png",
    };
    format!(
        "{created}-{app}-{}-{kind}-{hint}-{}.{}",
        slug(window_id()),
        uuid8(),
        ext
    )
}

fn cli_artifact_manifest_path(instance: Option<&ConnectorInstance>) -> PathBuf {
    instance
        .and_then(|i| i.log_dir.clone())
        .unwrap_or_else(|| std::env::temp_dir().join("tauri-connector"))
        .join("artifacts")
        .join("manifest.jsonl")
}

fn latest_ref_cache_snapshot_id(resolved: &ResolvedConnection) -> Option<Value> {
    crate::snapshot::load_ref_cache_full(resolved, window_id())
        .ok()
        .flatten()
        .and_then(|cache| cache.snapshot_id)
        .map(Value::String)
}

fn latest_ref_cache_path(resolved: &ResolvedConnection) -> Option<Value> {
    let path = crate::snapshot::ref_cache_path(resolved, window_id());
    if path.exists() {
        Some(Value::String(path.to_string_lossy().to_string()))
    } else {
        None
    }
}

fn append_cli_artifact_manifest(
    instance: Option<&ConnectorInstance>,
    artifact: &Value,
) -> Result<(), String> {
    let path = cli_artifact_manifest_path(instance);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create artifact manifest dir {}: {e}",
                parent.display()
            )
        })?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Failed to open artifact manifest {}: {e}", path.display()))?;
    let line = serde_json::to_string(artifact).map_err(|e| e.to_string())?;
    writeln!(file, "{line}")
        .map_err(|e| format!("Failed to write artifact manifest {}: {e}", path.display()))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_screenshot_artifact(
    target: &Path,
    bytes: &[u8],
    overwrite: bool,
) -> Result<ArtifactWrite, String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }

    if overwrite {
        std::fs::write(target, bytes)
            .map_err(|e| format!("Failed to write {}: {e}", target.display()))?;
        return Ok(ArtifactWrite {
            path: target.to_path_buf(),
            requested_path: target.to_path_buf(),
            resolved_from_collision: false,
            overwrote: true,
        });
    }

    for attempt in 0..50 {
        let candidate = if attempt == 0 {
            target.to_path_buf()
        } else {
            collision_path(target, attempt)
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                f.write_all(bytes)
                    .map_err(|e| format!("Failed to write {}: {e}", candidate.display()))?;
                let _ = f.sync_all();
                return Ok(ArtifactWrite {
                    path: candidate,
                    requested_path: target.to_path_buf(),
                    resolved_from_collision: attempt > 0,
                    overwrote: false,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to write {}: {e}", candidate.display())),
        }
    }
    Err("failed to allocate unique screenshot path after 50 attempts".to_string())
}

fn collision_path(path: &Path, attempt: usize) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("screenshot");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("png");
    let suffix = uuid8();
    path.with_file_name(format!("{stem}-{attempt:04}-{suffix}.{ext}"))
}

fn slug(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(48).collect()
}

fn uuid8() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:08x}", (nanos as u64) ^ u64::from(std::process::id()))[0..8].to_string()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut msg = bytes.to_vec();
    msg.push(0x80);
    while !(msg.len() + 8).is_multiple_of(64) {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let offset = i * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    h.iter().map(|word| format!("{word:08x}")).collect()
}

/// Get cached DOM snapshot pushed from frontend.
pub async fn cached_dom(client: &ConnectorClient, window_id: &str) -> Result<(), String> {
    let result = client
        .send(json!({ "type": "get_cached_dom", "window_id": window_id }))
        .await?;
    match &result {
        Value::String(s) => println!("{s}"),
        _ => println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        ),
    }
    Ok(())
}

/// Find elements by CSS selector, XPath, or text.
pub async fn find(client: &ConnectorClient, selector: &str, strategy: &str) -> Result<(), String> {
    let result = client
        .send(json!({
            "type": "find_element",
            "selector": selector,
            "strategy": strategy,
            "window_id": window_id(),
        }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Get element metadata from Alt+Shift+Click picker.
pub async fn pointed(client: &ConnectorClient) -> Result<(), String> {
    let result = client
        .send(json!({ "type": "get_pointed_element" }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Resize a window.
pub async fn resize(
    client: &ConnectorClient,
    window_id: &str,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let result = client
        .send(json!({
            "type": "window_resize",
            "window_id": window_id,
            "width": width,
            "height": height,
        }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Run a Tauri IPC command.
pub async fn ipc_exec(
    client: &ConnectorClient,
    command: &str,
    args_json: Option<&str>,
) -> Result<(), String> {
    let args: Option<Value> = args_json
        .map(|s| serde_json::from_str(s).map_err(|e| format!("Invalid JSON args: {e}")))
        .transpose()?;

    let mut cmd = json!({
        "type": "ipc_execute_command",
        "command": command,
    });
    if let Some(a) = args {
        cmd["args"] = a;
    }
    let result = client.send_with_timeout(cmd, 30_000).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Start or stop IPC monitoring.
pub async fn ipc_monitor(client: &ConnectorClient, action: &str) -> Result<(), String> {
    let result = client
        .send(json!({ "type": "ipc_monitor", "action": action, "window_id": window_id() }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Get captured IPC traffic.
pub async fn ipc_captured(
    client: &ConnectorClient,
    filter: Option<&str>,
    pattern: Option<&str>,
    since: Option<u64>,
    limit: usize,
) -> Result<(), String> {
    let mut cmd = json!({ "type": "ipc_get_captured", "limit": limit });
    if let Some(f) = filter {
        cmd["filter"] = json!(f);
    }
    if let Some(p) = pattern {
        cmd["pattern"] = json!(p);
    }
    if let Some(s) = since {
        cmd["since"] = json!(s);
    }
    let result = client.send(cmd).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Emit a custom Tauri event.
pub async fn ipc_emit(
    client: &ConnectorClient,
    event_name: &str,
    payload_json: Option<&str>,
) -> Result<(), String> {
    let payload: Option<Value> = payload_json
        .map(|s| serde_json::from_str(s).map_err(|e| format!("Invalid JSON payload: {e}")))
        .transpose()?;

    let mut cmd = json!({
        "type": "ipc_emit_event",
        "event_name": event_name,
    });
    if let Some(p) = payload {
        cmd["payload"] = p;
    }
    let result = client.send(cmd).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Start listening for Tauri events.
pub async fn event_listen(client: &ConnectorClient, events: &str) -> Result<(), String> {
    let event_list: Vec<String> = events.split(',').map(|s| s.trim().to_string()).collect();
    let result = client
        .send(json!({
            "type": "ipc_listen",
            "action": "start",
            "events": event_list,
        }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Get captured events.
pub async fn event_captured(
    client: &ConnectorClient,
    pattern: Option<&str>,
    since: Option<u64>,
    limit: usize,
) -> Result<(), String> {
    let mut cmd = json!({ "type": "event_get_captured", "limit": limit });
    if let Some(p) = pattern {
        cmd["pattern"] = json!(p);
    }
    if let Some(s) = since {
        cmd["since"] = json!(s);
    }
    let result = client.send(cmd).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Stop listening for events.
pub async fn event_stop(client: &ConnectorClient) -> Result<(), String> {
    let result = client
        .send(json!({
            "type": "ipc_listen",
            "action": "stop",
        }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Clear logs, IPC traffic, events, or all.
pub async fn clear_logs(client: &ConnectorClient, target: &str) -> Result<(), String> {
    let source = match target {
        "logs" => "console",
        "ipc" => "ipc",
        "events" => "events",
        "runtime" => "runtime",
        "all" => "all",
        _ => {
            return Err(format!(
                "Unknown target: {target}. Use: logs, ipc, events, runtime, all"
            ))
        }
    };
    let result = client
        .send(json!({ "type": "clear_logs", "source": source }))
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

/// Get captured frontend runtime events.
#[allow(clippy::too_many_arguments)]
pub async fn runtime(
    client: &ConnectorClient,
    limit: usize,
    kind: Option<&str>,
    level: Option<&str>,
    pattern: Option<&str>,
    since: Option<u64>,
    since_mark: Option<&str>,
    window_id: &str,
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "runtime_get_captured",
        "limit": limit,
        "window_id": window_id,
    });
    if let Some(kind) = kind {
        cmd["kind"] = json!(kind);
    }
    if let Some(level) = level {
        cmd["level"] = json!(level);
    }
    if let Some(pattern) = pattern {
        cmd["pattern"] = json!(pattern);
    }
    if let Some(since) = since {
        cmd["since"] = json!(since);
    }
    if let Some(since_mark) = since_mark {
        cmd["since_mark"] = json!(since_mark);
    }
    let result = client.send(cmd).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

pub async fn artifacts_list(
    client: &ConnectorClient,
    kind: Option<&str>,
    limit: usize,
) -> Result<(), String> {
    let mut cmd = json!({ "type": "artifact_list", "limit": limit });
    if let Some(kind) = kind {
        cmd["kind"] = json!(kind);
    }
    print_json_result(client.send(cmd).await)
}

pub async fn artifact_show(
    client: &ConnectorClient,
    artifact: &str,
    include_base64: bool,
) -> Result<(), String> {
    let args = json!({"artifactId":artifact,"includeImage":include_base64});
    let mut result =
        if connector_client::inspection::protected_artifact_request("artifact_read", &args) {
            client.inspect("artifact_read", &args).await?
        } else {
            client
                .send(json!({"type":"artifact_read","artifact":artifact}))
                .await?
        };
    if !include_base64 {
        if let Some(obj) = result.as_object_mut() {
            obj.remove("base64");
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

pub async fn artifact_prune(
    client: &ConnectorClient,
    keep: usize,
    kind: Option<&str>,
    delete_files: bool,
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "artifact_prune",
        "keep": keep,
        "delete_files": delete_files,
    });
    if let Some(kind) = kind {
        cmd["kind"] = json!(kind);
    }
    print_json_result(client.send(cmd).await)
}

pub async fn artifact_compare(
    client: &ConnectorClient,
    before: &str,
    after: &str,
    threshold: f64,
) -> Result<(), String> {
    let args = json!({"baselineId":before,"currentId":after});
    if connector_client::inspection::protected_artifact_request("artifact_compare", &args) {
        if threshold != 0.0 {
            return Err("invalid_arguments: protected comparison reports contract compatibility and byte equality; nonzero threshold is unsupported".into());
        }
        return print_json_result(client.inspect("artifact_compare", &args).await);
    }
    print_json_result(
        client
            .send(json!({
                "type": "artifact_compare",
                "before": before,
                "after": after,
                "threshold": threshold,
            }))
            .await,
    )
}

pub async fn debug_mark(client: &ConnectorClient, label: Option<&str>) -> Result<(), String> {
    let mut cmd = json!({ "type": "debug_mark" });
    if let Some(label) = label {
        cmd["label"] = json!(label);
    }
    print_json_result(client.send(cmd).await)
}

#[allow(clippy::too_many_arguments)]
pub async fn debug_snapshot(
    client: &ConnectorClient,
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
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "debug_snapshot",
        "window_id": window_id,
        "include_dom": include_dom,
        "include_screenshot": include_screenshot,
        "include_logs": include_logs,
        "include_ipc": include_ipc,
        "include_events": include_events,
        "include_runtime": include_runtime,
    });
    if let Some(since) = since {
        cmd["since"] = json!(since);
    }
    if let Some(since_mark) = since_mark {
        cmd["since_mark"] = json!(since_mark);
    }
    if let Some(max_tokens) = max_tokens {
        cmd["max_tokens"] = json!(max_tokens);
    }
    if let Some(name_hint) = screenshot_name_hint {
        cmd["screenshot_name_hint"] = json!(name_hint);
    }
    print_json_result(client.send_with_timeout(cmd, 60_000).await)
}

#[allow(clippy::too_many_arguments)]
pub async fn act_and_verify(
    client: &ConnectorClient,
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
) -> Result<(), String> {
    let mut cmd = json!({
        "type": "webview_act_and_verify",
        "action": action,
        "timeout": timeout,
        "verify_dom": verify_dom,
        "verify_screenshot": verify_screenshot,
        "include_logs": include_logs,
        "include_ipc": include_ipc,
        "include_runtime": include_runtime,
        "window_id": window_id,
    });
    if let Some(selector) = selector {
        cmd["selector"] = json!(selector);
    }
    if let Some(text) = text {
        cmd["text"] = json!(text);
    }
    if let Some(key) = key {
        cmd["key"] = json!(key);
    }
    if let Some(target_selector) = target_selector {
        cmd["target_selector"] = json!(target_selector);
    }
    if let Some(wait_for_selector) = wait_for_selector {
        cmd["wait_for_selector"] = json!(wait_for_selector);
    }
    if let Some(wait_for_text) = wait_for_text {
        cmd["wait_for_text"] = json!(wait_for_text);
    }
    print_json_result(client.send_with_timeout(cmd, timeout + 60_000).await)
}

/// Forward workflow lifecycle requests to the application-owned service.
pub async fn workflow(
    client: &ConnectorClient,
    host: &str,
    port: u16,
    command: crate::WorkflowCommand,
    selected_window: &str,
    app_instance_id: Option<&str>,
) -> Result<i32, String> {
    let (operation, args) = match command {
        crate::WorkflowCommand::Run { spec, wait_ms } => {
            let text = read_batch_spec_input(&spec)?;
            let spec: Value = serde_json::from_str(&text)
                .map_err(|error| format!("Invalid workflow JSON: {error}"))?;
            ("workflow_run", json!({ "spec": spec, "waitMs": wait_ms }))
        }
        crate::WorkflowCommand::Get {
            run_id,
            cursor,
            include,
            evidence_id,
            offset,
        } => {
            let mut args = json!({ "runId": run_id });
            if let Some(cursor) = cursor {
                args["cursor"] = json!(cursor);
            }
            if !include.is_empty() {
                args["include"] = json!(include);
            }
            if let Some(evidence_id) = evidence_id {
                args["evidenceId"] = json!(evidence_id);
            }
            if let Some(offset) = offset {
                args["offset"] = json!(offset);
            }
            ("workflow_get", args)
        }
        crate::WorkflowCommand::Cancel { run_id } => ("workflow_cancel", json!({"runId":run_id})),
        crate::WorkflowCommand::Resume {
            run_id,
            expected_revision,
            checkpoint_id,
            intent,
        } => (
            "workflow_resume",
            json!({"runId":run_id,"expectedRevision":expected_revision,"checkpointId":checkpoint_id,"intent":intent}),
        ),
        crate::WorkflowCommand::Capabilities => {
            ("workflow_capabilities", json!({"windowId":selected_window}))
        }
    };
    let report =
        connector_mcp_server::tools::dispatch_tool(client, host, port, operation, &args).await?;
    if let (Some(run_id), Some(instance)) =
        (report.get("runId").and_then(Value::as_str), app_instance_id)
    {
        if let Err(error) = crate::identity_binding::save(
            run_id,
            &crate::identity_binding::Binding {
                app_instance_id: instance.into(),
                host: host.into(),
                port,
            },
        ) {
            eprintln!("Warning: could not retain instance binding: {error}; recover with --app-instance-id {instance}");
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
    );
    Ok(if operation == "workflow_capabilities" {
        0
    } else {
        connector_mcp_server::tools::workflow_result_exit_code(&report)
    })
}

/// Run a JSON batch of MCP tool actions through the shared batch executor,
/// dispatching each action via the standalone MCP server's tool table so the
/// CLI speaks the exact same vocabulary as both MCP servers.
#[allow(clippy::too_many_arguments)]
pub async fn batch(
    client: &ConnectorClient,
    host: &str,
    port: u16,
    spec_input: &str,
    save: Option<&Path>,
    mode: Option<&str>,
    continue_on_error: bool,
    max_parallel: Option<usize>,
    window_id: &str,
) -> Result<(), String> {
    let text = read_batch_spec_input(spec_input)?;
    let value = prepare_batch_spec_value(
        &text,
        mode,
        continue_on_error,
        max_parallel,
        save,
        window_id,
    )?;

    let report = connector_client::batch::run_from_value(&value, |tool, targs| async move {
        if tool.starts_with("workflow_") {
            return Err("workflow lifecycle operations cannot be nested in batch_actions".into());
        }
        connector_mcp_server::tools::dispatch_tool(client, host, port, &tool, &targs).await
    })
    .await?;

    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    if report.ok {
        Ok(())
    } else {
        Err(format!(
            "batch finished with {} failed and {} skipped action(s)",
            report.failed, report.skipped
        ))
    }
}

/// Resolve the batch spec argument: '-' reads stdin, inline JSON is used
/// verbatim, anything else is treated as a file path.
fn read_batch_spec_input(spec: &str) -> Result<String, String> {
    let trimmed = spec.trim();
    if trimmed == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| format!("Failed to read batch spec from stdin: {e}"))?;
        return Ok(buf);
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Ok(trimmed.to_string());
    }
    std::fs::read_to_string(trimmed)
        .map_err(|e| format!("Failed to read batch spec file '{trimmed}': {e}"))
}

/// Parse the spec text and apply CLI overrides (mode, stopOnError,
/// maxParallel, save) plus the CLI-wide --window-id as the default windowId
/// for actions that don't set one themselves.
fn prepare_batch_spec_value(
    text: &str,
    mode: Option<&str>,
    continue_on_error: bool,
    max_parallel: Option<usize>,
    save: Option<&Path>,
    window_id: &str,
) -> Result<Value, String> {
    let mut value: Value =
        serde_json::from_str(text).map_err(|e| format!("Invalid batch spec JSON: {e}"))?;

    // Bare-array shorthand: wrap so overrides below have an object to land on.
    if value.is_array() {
        value = json!({ "actions": value });
    }
    if !value.is_object() {
        return Err("batch spec must be a JSON object or array".to_string());
    }
    if let Some(mode) = mode {
        if mode != "sequential" && mode != "parallel" {
            return Err(format!(
                "--mode must be 'sequential' or 'parallel', got '{mode}'"
            ));
        }
        value["mode"] = json!(mode);
    }
    if continue_on_error {
        value["stopOnError"] = json!(false);
    }
    if let Some(max) = max_parallel {
        value["maxParallel"] = json!(max);
    }
    if let Some(path) = save {
        value["save"] = json!(path.to_string_lossy());
    }
    if window_id != "main" {
        if let Some(actions) = value.get_mut("actions").and_then(|v| v.as_array_mut()) {
            for action in actions.iter_mut() {
                let Some(action_obj) = action.as_object_mut() else {
                    continue;
                };
                let args = action_obj.entry("args").or_insert_with(|| json!({}));
                if args.is_null() {
                    *args = json!({});
                }
                if let Some(obj) = args.as_object_mut() {
                    obj.entry("windowId").or_insert_with(|| json!(window_id));
                }
            }
        }
    }
    Ok(value)
}

/// List or release resource quarantines left by unknown outcomes.
pub async fn resources(
    client: &ConnectorClient,
    action: &str,
    request_id: Option<&str>,
    all: bool,
) -> Result<(), String> {
    let mut command = json!({ "type": "resources", "action": action });
    if let Some(request_id) = request_id {
        command["request_id"] = json!(request_id);
    }
    if all {
        command["all"] = json!(true);
    }
    let result = client.send(command).await?;
    print!("{}", format_resources(&result));
    Ok(())
}

fn format_resources(result: &Value) -> String {
    let mut out = String::new();
    if let Some(released) = result["released"].as_array() {
        if released.is_empty() {
            out.push_str("Nothing released\n");
        }
        for entry in released {
            out.push_str(&format!(
                "released {} ({})\n",
                entry["requestId"]
                    .as_str()
                    .or(entry["id"].as_str())
                    .unwrap_or("?"),
                entry["reason"].as_str().unwrap_or("unknown")
            ));
        }
    }
    let quarantined = result["quarantined"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if quarantined.is_empty() {
        out.push_str("No quarantined resources\n");
    }
    for entry in &quarantined {
        let scopes: Vec<&str> = entry["resources"]
            .as_array()
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        // 0.17.8+ plugins report when the quarantine expires on its own.
        let expires = entry["expiresInMs"]
            .as_u64()
            .map(|ms| format!(", expires in {}s", ms.div_ceil(1000)))
            .unwrap_or_default();
        out.push_str(&format!(
            "quarantined {} ({}) scopes: {}{expires}\n",
            entry["requestId"]
                .as_str()
                .or(entry["id"].as_str())
                .unwrap_or("?"),
            entry["reason"].as_str().unwrap_or("unknown"),
            scopes.join(", ")
        ));
    }
    // Identical lines (older plugins record one per settlement) print once
    // with a count, in first-seen order.
    let mut late_lines: Vec<(String, usize)> = Vec::new();
    for entry in result["lateSettlements"].as_array().into_iter().flatten() {
        let line = format!(
            "late result {}: {}{}",
            entry["requestId"].as_str().unwrap_or("?"),
            entry["outcome"].as_str().unwrap_or("?"),
            if entry["releasedQuarantine"].as_bool() == Some(true) {
                " (released quarantine)"
            } else {
                ""
            }
        );
        match late_lines.iter_mut().find(|(seen, _)| *seen == line) {
            Some((_, count)) => *count += 1,
            None => late_lines.push((line, 1)),
        }
    }
    for (line, count) in late_lines {
        if count > 1 {
            out.push_str(&format!("{line} (x{count})\n"));
        } else {
            out.push_str(&format!("{line}\n"));
        }
    }
    out
}

fn print_json_result(result: Result<Value, String>) -> Result<(), String> {
    let result = result?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    Ok(())
}

pub(crate) fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [255u8; 256];
    for (i, &c) in TABLE.iter().enumerate() {
        lookup[c as usize] = i as u8;
    }

    let input = input.as_bytes();
    let mut output = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;

    for &byte in input {
        if byte == b'=' || byte == b'\n' || byte == b'\r' || byte == b' ' {
            continue;
        }
        let val = lookup[byte as usize];
        if val == 255 {
            return Err(format!("Invalid base64 character: {}", byte as char));
        }
        buf = (buf << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {

    #[test]
    fn silent_pages_and_old_plugins_get_a_hint() {
        let hinted = super::page_silent_hint("{\"error\":\"WS bridge timeout\"}".into());
        assert!(hinted.contains("windows focus") && hinted.contains("--bring-to-front"));
        assert_eq!(super::page_silent_hint("boom".into()), "boom");
        let old =
            super::window_focus_error("unknown variant `window_focus`, expected one of ...".into());
        assert!(old.contains("0.17.4"));
    }

    use super::sha256_hex;
    use super::{prepare_batch_spec_value, read_batch_spec_input};
    use serde_json::json;

    #[test]
    fn only_pre_dispatch_ref_misses_are_retried_with_local_selectors() {
        assert!(super::is_pre_dispatch_ref_miss(
            "No snapshot refs cached for window 'main'. Run webview_dom_snapshot(mode:'ai') again."
        ));
        let stale = json!({"error": "ref gone", "outcome": {"execution": "not_dispatched", "error": {"code": "stale_ref"}}});
        assert!(super::is_pre_dispatch_ref_miss(&stale.to_string()));
        let dispatched = json!({"error": "x", "outcome": {"execution": "failed", "error": {"code": "stale_ref"}}});
        assert!(!super::is_pre_dispatch_ref_miss(&dispatched.to_string()));
        let other = json!({"error": "x", "outcome": {"execution": "not_dispatched", "error": {"code": "not_actionable"}}});
        assert!(!super::is_pre_dispatch_ref_miss(&other.to_string()));
        assert!(!super::is_pre_dispatch_ref_miss(
            "outcome_unknown: Request timeout"
        ));
    }

    #[test]
    fn split_snapshots_report_and_cache_every_ref() {
        let entry = |selector: &str| -> crate::snapshot::RefEntry {
            serde_json::from_value(json!({"tag": "button", "name": "", "selector": selector}))
                .unwrap()
        };
        let inline: super::RefMap = [("e0".to_string(), entry("#a"))].into();
        let all: super::RefMap = [
            ("e0".to_string(), entry("#stale")),
            ("e1".to_string(), entry("#b")),
            ("e2".to_string(), entry("#c")),
        ]
        .into();
        let merged = super::merge_snapshot_refs(inline.clone(), Some(all));
        assert_eq!(merged.len(), 3);
        assert_eq!(merged["e0"].selector, "#a");
        assert_eq!(
            super::ref_count_summary("ai", 1, merged.len()),
            "3 refs captured (1 inline, 2 in subtree files)"
        );
        assert_eq!(super::merge_snapshot_refs(inline, None).len(), 1);
        assert_eq!(super::ref_count_summary("ai", 4, 4), "4 refs captured");
        assert_eq!(super::ref_count_summary("ai", 0, 0), "0 refs captured");
        let plain = super::ref_count_summary("accessibility", 0, 0);
        assert!(
            plain.starts_with("No @eN refs: accessibility snapshots"),
            "{plain}"
        );
        assert!(plain.contains("snapshot -i"), "{plain}");
    }

    #[test]
    fn eval_sends_custom_page_deadlines_only() {
        let default = super::execute_js_command("1", 30_000);
        assert!(default.get("timeout_ms").is_none());
        let custom = super::execute_js_command("1", 120_000);
        assert_eq!(custom["timeout_ms"], 120_000);
    }

    #[tokio::test]
    async fn eval_rejects_empty_scripts_before_sending() {
        let client = connector_client::ConnectorClient::new();
        let error = super::eval_js(&client, "   ", None).await.unwrap_err();
        assert!(error.contains("needs a script"), "{error}");
    }

    #[test]
    fn screenshot_warnings_are_printed_with_their_code() {
        let warnings =
            json!([{"code":"page_hidden","message":"The page reports visibilityState=hidden"}]);
        assert_eq!(
            super::screenshot_warning_messages(&warnings),
            vec!["page_hidden: The page reports visibilityState=hidden".to_string()]
        );
        assert!(super::screenshot_warning_messages(&serde_json::Value::Null).is_empty());
    }

    #[test]
    fn default_screenshot_falls_back_only_when_protected_capture_is_unavailable() {
        for (error, expected) in [
            (
                r#"{"code":"unauthorized","message":"x"}"#,
                Some("unauthorized"),
            ),
            (
                "capability_unavailable: no backend",
                Some("capability_unavailable"),
            ),
            (
                r#"Error: {"code":"protocol_mismatch"}"#,
                Some("protocol_mismatch"),
            ),
            (r#"{"code":"window_not_visible","message":"hidden"}"#, None),
            (r#"{"code":"screen_locked","message":"unlock"}"#, None),
            ("Screenshot failed: screen_locked: unlock", None),
            (
                r#"{"code":"capture_context_changed","message":"reloaded"}"#,
                None,
            ),
            // 0.17.6 live retest: prefixed bridge refusals fell back to the
            // legacy renderer ("snapdom not available").
            (
                "Screenshot failed: not_dispatched: window_not_visible: the page did not answer",
                None,
            ),
            (
                "Screenshot failed: not_dispatched: page_navigating: retry",
                None,
            ),
            (r#"{"code":"resource_busy","message":"held"}"#, None),
            ("outcome_unknown: deadline", None),
            // 0.17.7: no bridge client, or a 0.17.6 plugin refusing a
            // navigating document, must not run the legacy page script.
            (
                r#"{"code":"bridge_not_connected","message":"no bridge"}"#,
                None,
            ),
            (
                r#"{"code":"not_dispatched","message":"not_dispatched: Target document is navigating"}"#,
                None,
            ),
        ] {
            assert_eq!(
                super::default_capture_fallback(error).as_deref(),
                expected,
                "{error}"
            );
        }
    }

    #[test]
    fn default_screenshot_output_keeps_legacy_fields_and_adds_capture_shape() {
        let artifact = super::ArtifactWrite {
            path: std::path::PathBuf::from("/tmp/a.png"),
            requested_path: std::path::PathBuf::from("/tmp/a.png"),
            resolved_from_collision: false,
            overwrote: true,
        };
        let report = json!({
            "captureSource": "webview_native",
            "image": {"widthPx": 1200, "heightPx": 800},
            "viewport": {"widthCss": 1200.0, "heightCss": 800.0, "devicePixelRatio": 1.0},
            "geometry": {"status": "known"},
            "fallbacks": [],
        });
        let metadata = json!({"sha256": "abc"});
        let out = super::default_screenshot_output(
            report,
            &artifact,
            &metadata,
            &[0u8; 4096],
            1200,
            800,
            json!([]),
        );
        for key in [
            "path", "width", "height", "sizeKb", "sha256", "artifact", "warnings",
        ] {
            assert!(out.get(key).is_some(), "{key}");
        }
        assert_eq!(out["width"], 1200);
        assert_eq!(out["sizeKb"], 4);
        assert_eq!(out["captureSource"], "webview_native");
        assert_eq!(out["viewport"]["heightCss"], 800.0);
    }

    #[test]
    fn budget_downscale_is_reported_in_the_output_artifact_and_warnings() {
        // Inter, Hub 1.0.294: a maximized 6K Retina window (6016x3384 px)
        // is downscaled by the plugin instead of failing; the CLI keeps
        // the report and prints its warning.
        let downscale = json!({
            "applied": true, "reason": "capture_budget", "scale": 0.8865,
            "originalPx": {"width": 6016.0, "height": 3384.0},
            "imagePx": {"width": 5333, "height": 3000}, "maxPixels": 16_000_000,
        });
        let report = json!({
            "artifactId": "inst:artifact:1",
            "captureSource": "webview_native",
            "image": {"widthPx": 5333, "heightPx": 3000, "mimeType": "image/png"},
            "viewport": {"widthCss": 3008.0, "heightCss": 1692.0, "devicePixelRatio": 2.0},
            "downscale": downscale.clone(),
            "warnings": [{"code": "capture_downscaled", "message": "the 6016x3384 px capture exceeds the budget"}],
            "base64": "AAAA",
        });
        let written = super::ArtifactWrite {
            path: std::path::PathBuf::from("/tmp/big.png"),
            requested_path: std::path::PathBuf::from("/tmp/big.png"),
            resolved_from_collision: false,
            overwrote: false,
        };
        let artifact = super::screenshot_artifact(&report, &written, &[0u8; 16], "png", None);
        assert_eq!(artifact["downscale"], downscale);
        assert_eq!(artifact["width"], 5333);
        let out = super::source_screenshot_output(
            report.clone(),
            Some("/tmp/big.png"),
            Some(&[0u8; 16]),
            false,
            Some(artifact),
        );
        assert_eq!(out["downscale"], downscale);
        assert_eq!(out["width"], 5333);
        let messages = super::screenshot_warning_messages(&out["warnings"]);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].starts_with("capture_downscaled: the 6016x3384 px"));
    }

    #[test]
    fn screenshot_output_has_one_shape_for_every_source() {
        // R2: the default capture and `--source window_native` printed
        // different fields. Both now carry the same top-level keys.
        let report = json!({
            "artifactId": "inst:artifact:1",
            "captureSource": "window_native",
            "sourceSelection": {"requested": "window_native"},
            "storage": "protected_memory",
            "retainedUntil": 9,
            "capturedAt": 1,
            "image": {"widthPx": 1200, "heightPx": 800, "mimeType": "image/png"},
            "viewport": {"widthCss": 1200.0},
            "fallbacks": [],
            "base64": "AAAA",
        });
        let artifact = super::ArtifactWrite {
            path: std::path::PathBuf::from("/tmp/a.png"),
            requested_path: std::path::PathBuf::from("/tmp/a.png"),
            resolved_from_collision: false,
            overwrote: false,
        };
        let default = super::default_screenshot_output(
            report.clone(),
            &artifact,
            &json!({"sha256": "abc", "artifactId": "shot_a"}),
            &[0u8; 2048],
            1200,
            800,
            json!([]),
        );
        let written = super::ArtifactWrite {
            path: std::path::PathBuf::from("/tmp/b.png"),
            requested_path: std::path::PathBuf::from("/tmp/b.png"),
            resolved_from_collision: false,
            overwrote: true,
        };
        let explicit = super::source_screenshot_output(
            report.clone(),
            Some("/tmp/b.png"),
            Some(&[0u8; 2048]),
            true,
            Some(super::screenshot_artifact(
                &report,
                &written,
                &[0u8; 2048],
                "png",
                None,
            )),
        );
        let shared = [
            "path",
            "exportedPath",
            "requestedPath",
            "resolvedFromCollision",
            "overwrote",
            "artifact",
            "viewportCrop",
            "sha256",
            "width",
            "height",
            "sizeKb",
            "warnings",
            "artifactId",
            "captureSource",
            "sourceSelection",
            "storage",
            "retainedUntil",
            "capturedAt",
            "image",
            "viewport",
            "fallbacks",
        ];
        for key in shared {
            assert!(default.get(key).is_some(), "default lacks {key}");
            assert!(explicit.get(key).is_some(), "--source lacks {key}");
        }
        assert!(default.get("base64").is_none() && explicit.get("base64").is_none());
        assert_eq!(default["artifactId"], "inst:artifact:1");
        assert_eq!(default["artifact"]["artifactId"], "shot_a");
        // 0.17.8: `--bring-to-front`/`--source` printed an 11-key artifact
        // whose id was the plugin's `inst:artifact:..`; the default printed
        // 25 keys with `shot_<stem>`. Both now use `screenshot_artifact`
        // (26 keys since 0.17.12 added `downscale`).
        let default_artifact =
            super::screenshot_artifact(&report, &artifact, &[0u8; 2048], "png", None);
        let keys = |v: &serde_json::Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&explicit["artifact"]), keys(&default_artifact));
        assert_eq!(keys(&default_artifact).len(), 26);
        assert_eq!(explicit["artifact"]["artifactId"], "shot_b");
        assert_eq!(default_artifact["artifactId"], "shot_a");
        assert_eq!(
            explicit["artifact"]["protectedArtifactId"],
            "inst:artifact:1"
        );
        assert_eq!(explicit["artifactId"], default["artifactId"]);
        let mut top_default = keys(&default);
        let mut top_explicit = keys(&explicit);
        top_default.retain(|k| k != "artifact");
        top_explicit.retain(|k| k != "artifact");
        assert_eq!(top_default, top_explicit);
        assert_eq!(default["exportedPath"], "/tmp/a.png");
        assert_eq!(explicit["path"], "/tmp/b.png");
        assert_eq!(explicit["width"], 1200);
        assert_eq!(explicit["sizeKb"], 2);
        assert_eq!(explicit["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(explicit["overwrote"], true);
        assert_eq!(explicit["artifact"]["path"], "/tmp/b.png");
        // An older plugin reports no viewportCrop: it is still present.
        assert_eq!(default["viewportCrop"]["basis"], "not_reported");
        let unexported = super::source_screenshot_output(report, None, None, false, None);
        assert_eq!(unexported["path"], serde_json::Value::Null);
        assert_eq!(unexported["artifact"], serde_json::Value::Null);
        assert_eq!(unexported["height"], 800);
        assert!(unexported.get("viewportCrop").is_some());
    }

    #[test]
    fn viewport_crop_is_lifted_or_derived_never_missing() {
        let crop = json!({"cropped":true,"basis":"css_viewport","rectPx":{"x":0,"y":84,"width":10,"height":10},"windowPx":{"width":10,"height":94}});
        let mut reported = json!({"viewportCrop": crop.clone()});
        super::ensure_viewport_crop(&mut reported);
        assert_eq!(reported["viewportCrop"], crop);
        let mut legacy = json!({"artifact": {"viewportCrop": crop.clone()}});
        super::ensure_viewport_crop(&mut legacy);
        assert_eq!(legacy["viewportCrop"], crop);
        let mut geometry =
            json!({"geometry":{"cropPx":[0,0,2800,1736]},"width":2800,"height":1736});
        super::ensure_viewport_crop(&mut geometry);
        assert_eq!(geometry["viewportCrop"]["rectPx"]["width"], 2800.0);
    }

    #[test]
    fn screenshots_retry_page_changes_and_dropped_connections() {
        use super::{screenshot_retry, settle_screenshot_error, ScreenshotRetry};
        // R2: capture_context_changed on the first default shot.
        let changed = r#"{"code":"capture_context_changed","message":"capture_context_changed: viewport, page or mask changed","stage":"screenshot"}"#;
        assert_eq!(screenshot_retry(changed), Some(ScreenshotRetry::Page));
        assert_eq!(
            screenshot_retry(&format!("Error: {changed}")),
            Some(ScreenshotRetry::Page)
        );
        // Inter: a screenshot during reload.
        let closed =
            "outcome_unknown: Connection closed (requestId: r1); remote execution may continue";
        assert_eq!(screenshot_retry(closed), Some(ScreenshotRetry::Reconnect));
        let settled: serde_json::Value =
            serde_json::from_str(&settle_screenshot_error(closed.into(), 3)).unwrap();
        assert_eq!(settled["code"], "page_navigating");
        assert_eq!(settled["retryableBeforeDispatch"], true);
        assert_eq!(settle_screenshot_error(changed.into(), 3), changed);
        let hidden = r#"{"code":"window_not_visible","message":"hidden"}"#;
        assert_eq!(screenshot_retry(hidden), None);
        let navigating = r#"{"code":"not_dispatched","message":"not_dispatched: Target document is navigating"}"#;
        assert_eq!(screenshot_retry(navigating), Some(ScreenshotRetry::Page));
        assert!(settle_screenshot_error(navigating.into(), 3)
            .contains("\"retryableBeforeDispatch\":true"));
        assert_eq!(
            screenshot_retry("outcome_unknown: Request timeout (requestId: r)"),
            None
        );
    }

    #[test]
    fn screenshot_retakes_are_reported() {
        let used = json!({"from":"window_native","to":"webview_native","reason":"uniform_image","outcome":"used"});
        assert_eq!(
            super::screenshot_fallback_note(Some(&used)).unwrap(),
            "window_native capture was uniform_image; used webview_native instead"
        );
        let failed = json!({"from":"dom_rendering","to":"webview_native","reason":"uniform_image","outcome":"failed","error":"capture_timeout"});
        assert!(super::screenshot_fallback_note(Some(&failed))
            .unwrap()
            .ends_with("retake failed: capture_timeout"));
        assert!(super::screenshot_fallback_note(None).is_none());
        assert!(super::screenshot_fallback_note(Some(&serde_json::Value::Null)).is_none());
    }

    #[test]
    fn repeated_late_results_print_once_with_a_count() {
        let entry = json!({"requestId": "req-7", "outcome": "lost", "releasedQuarantine": false});
        let text = super::format_resources(&json!({
            "quarantined": [],
            "lateSettlements": [entry.clone(), entry.clone(), entry,
                {"requestId": "req-8", "outcome": "lost", "releasedQuarantine": false}]
        }));
        assert_eq!(text.matches("late result req-7").count(), 1, "{text}");
        assert!(text.contains("late result req-7: lost (x3)\n"), "{text}");
        assert!(text.contains("late result req-8: lost\n"), "{text}");
    }

    #[test]
    fn scroll_uses_the_container_finder_shared_with_the_plugin() {
        let plugin =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugin/js/scroll.js");
        // Published crates have no plugin directory next to them.
        if let Ok(canonical) = std::fs::read_to_string(plugin) {
            assert_eq!(super::SCROLL_JS, canonical, "re-copy plugin/js/scroll.js");
        }
        let refs = super::RefMap::new();
        let page = super::scroll_script(&refs, "down", 300, 0, 300, None);
        assert!(page.contains("connectorScroll"), "{page}");
        assert!(page.contains("(null, 0, 300)"), "{page}");
        assert!(!page.contains("window.scrollBy(0, 300)"), "{page}");
        let element = super::scroll_script(&refs, "left", 50, -50, 0, Some("#list"));
        assert!(element.contains("(el, -50, 0)"), "{element}");
    }

    #[test]
    fn resources_output_shows_when_a_quarantine_expires() {
        let text = super::format_resources(&serde_json::json!({
            "quarantined": [{"id": "q3", "requestId": "req-3", "reason": "outcome_unknown",
                "resources": ["backend"], "expiresInMs": 41_200}],
            "quarantineTtlMs": 60_000
        }));
        assert!(
            text.contains("quarantined req-3 (outcome_unknown) scopes: backend, expires in 42s"),
            "{text}"
        );
    }

    #[test]
    fn resources_output_names_request_ids_and_reasons() {
        let text = super::format_resources(&serde_json::json!({
            "released": [{"id": "q1", "requestId": "req-1", "reason": "outcome_unknown"}],
            "quarantined": [{"id": "q2", "requestId": null, "reason": "interrupted", "resources": ["backend", "ui"]}],
            "lateSettlements": [{"requestId": "req-0", "outcome": "succeeded", "releasedQuarantine": true}]
        }));
        assert!(text.contains("released req-1 (outcome_unknown)"), "{text}");
        assert!(
            text.contains("quarantined q2 (interrupted) scopes: backend, ui"),
            "{text}"
        );
        assert!(
            text.contains("late result req-0: succeeded (released quarantine)"),
            "{text}"
        );
    }

    #[test]
    fn log_times_are_local_with_an_offset_label() {
        let winnipeg = chrono::FixedOffset::west_opt(5 * 3600).unwrap();
        // 2026-10-27T16:18:05.250Z
        let ms = 1_793_117_885_250;
        assert_eq!(super::format_log_time(ms, &winnipeg), "11:18:05.250 -05:00");
        assert_eq!(
            super::format_log_time(ms, &chrono::Utc),
            "16:18:05.250 +00:00"
        );
    }

    #[test]
    fn batch_spec_inline_json_is_used_verbatim() {
        assert_eq!(
            read_batch_spec_input(r#"{"actions":[]}"#).unwrap(),
            r#"{"actions":[]}"#
        );
        assert_eq!(
            read_batch_spec_input(r#"[{"tool":"x"}]"#).unwrap(),
            r#"[{"tool":"x"}]"#
        );
        assert!(read_batch_spec_input("/no/such/spec-file.json").is_err());
    }

    #[test]
    fn batch_spec_overrides_apply() {
        let value = prepare_batch_spec_value(
            r#"{ "actions": [ { "tool": "bridge_status" } ] }"#,
            Some("parallel"),
            true,
            Some(3),
            Some(std::path::Path::new("/tmp/report.json")),
            "main",
        )
        .unwrap();
        assert_eq!(value["mode"], json!("parallel"));
        assert_eq!(value["stopOnError"], json!(false));
        assert_eq!(value["maxParallel"], json!(3));
        assert_eq!(value["save"], json!("/tmp/report.json"));
    }

    #[test]
    fn batch_spec_wraps_bare_array_and_injects_window_id() {
        let value = prepare_batch_spec_value(
            r#"[ { "tool": "bridge_status" }, { "tool": "read_logs", "args": { "windowId": "other" } } ]"#,
            None,
            false,
            None,
            None,
            "settings",
        )
        .unwrap();
        let actions = value["actions"].as_array().unwrap();
        // Missing windowId gets the CLI-wide default; explicit ones are kept.
        assert_eq!(actions[0]["args"]["windowId"], json!("settings"));
        assert_eq!(actions[1]["args"]["windowId"], json!("other"));
    }

    #[test]
    fn batch_spec_rejects_bad_mode_and_non_object() {
        assert!(prepare_batch_spec_value(
            r#"{ "actions": [] }"#,
            Some("sideways"),
            false,
            None,
            None,
            "main"
        )
        .is_err());
        assert!(prepare_batch_spec_value("42", None, false, None, None, "main").is_err());
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
