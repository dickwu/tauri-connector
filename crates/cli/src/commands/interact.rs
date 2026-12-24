//! Page actions and reads that target an element: click, type, scroll, get, wait, eval.

use super::*;
use crate::snapshot::{parse_ref, stored_ref, RefEntry};
use connector_client::tool_command::client_timeout_ms;
use connector_client::ConnectorError;

/// Command fields that name an element: a CSS selector or an `@ref`.
const TARGET_FIELDS: [&str; 2] = ["selector", "target_selector"];

/// Send a command that runs in the page; an error the page reports fails it.
pub(super) async fn page_command(
    client: &ConnectorClient,
    command: Value,
) -> Result<Value, ConnectorError> {
    let timeout_ms = client_timeout_ms(&command);
    page_result(client.call(command, timeout_ms).await?.result)
}

/// A page script reports its own failure as `{error, ...}`. Plugins up to
/// 0.17.12 pass some of those on as results.
fn page_result(result: Value) -> Result<Value, ConnectorError> {
    match result.get("error") {
        Some(error) if !error.is_null() => Err(ConnectorError::parse(&result.to_string())),
        _ => Ok(result),
    }
}

/// The version of the app's plugin if it is 0.17.12 or older.
pub(super) async fn older_plugin(
    client: &ConnectorClient,
) -> Result<Option<String>, ConnectorError> {
    let status = page_command(client, json!({ "type": "bridge_status" })).await?;
    // These plugins do not count refused handshakes. The version alone does not
    // tell a plugin built from newer sources.
    if status.get("refusedHandshakes").is_some() {
        return Ok(None);
    }
    let version = status["pluginVersion"].as_str().unwrap_or("an older one");
    Ok(Some(version.to_string()))
}

/// Fail when the app's plugin is too old for `what`.
pub(super) async fn require_newer_plugin(
    client: &ConnectorClient,
    what: &str,
) -> Result<(), String> {
    match older_plugin(client).await? {
        None => Ok(()),
        Some(version) => Err(format!("capability_unavailable: {what} needs a tauri-plugin-connector newer than 0.17.12 in the app, which has {version}; update it and restart the app")),
    }
}

/// `page_command` for a command with element targets. The plugin resolves
/// `@refs` itself, as it never gives a number to another element. The CLI steps
/// in only when the plugin no longer has a ref, and so nothing ran.
///
/// Plugins up to 0.17.12 are never sent a number: they start at e0 with every
/// snapshot, and another program may have taken one since.
pub(super) async fn target_command(
    client: &ConnectorClient,
    refs: &RefMap,
    mut command: Value,
) -> Result<Value, ConnectorError> {
    let ref_in =
        |target: &Value| Some(target.as_str()?.to_string()).filter(|t| parse_ref(t).is_some());
    if TARGET_FIELDS
        .iter()
        .all(|field| ref_in(&command[field]).is_none())
    {
        return page_command(client, command).await;
    }
    if older_plugin(client).await?.is_none() {
        match page_command(client, command.clone()).await {
            Err(error) if error.code() == "ref_not_cached" => {}
            result => return result,
        }
    }
    for field in TARGET_FIELDS {
        if let Some(target) = ref_in(&command[field]) {
            command[field] = json!(selector_of_ref(client, refs, &target).await?);
        }
    }
    page_command(client, command).await
}

/// A selector for the element that a stored ref names, and for no other one:
/// the page finds the element by the ref's identity and marks it. The selector
/// stored with the ref may lead elsewhere. The page may have changed, and
/// plugins up to 0.17.12 stored ones that match many elements.
pub(super) async fn selector_of_ref(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
) -> Result<String, ConnectorError> {
    // Another command may be about to use the mark that the element has. If the
    // page has copied the element with it, the mark must lead to neither of them.
    const MARK_JS: &str = r#"
      const name = 'data-connector-target';
      const selector = mark => '[' + name + '="' + mark + '"]';
      let mark = el.getAttribute(name);
      const marked = document.querySelectorAll(selector(mark));
      if (marked.length !== 1) {
        for (const copy of marked) copy.removeAttribute(name);
        mark = crypto.getRandomValues(new Uint32Array(2)).join('-');
        el.setAttribute(name, mark);
      }
      return document.querySelector(selector(mark)) === el ? selector(mark) : null;"#;
    let read = |error: String| ConnectorError::parse(&error);
    let script = build_resolve_and_act_script(target, refs, MARK_JS).map_err(read)?;
    let selector = exec_read_js(client, &script, 30_000).await.map_err(read)?;
    match page_result(selector)? {
        Value::String(selector) => Ok(selector),
        // Inside a shadow tree, for example.
        _ => Err(read(format!(
            "stale_ref: no selector reaches the element of {target}; take a new snapshot"
        ))),
    }
}

/// Fail unless the app means the stored element by a ref. `wait` sends plugins
/// up to 0.17.12 the number as well: they look for the element again at every
/// poll, and a mark would not move on to the node that takes its place.
pub(super) async fn require_same_ref(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
) -> Result<(), String> {
    let Some(ref_id) = parse_ref(target) else {
        return Ok(());
    };
    if older_plugin(client).await?.is_none() {
        return Ok(());
    }
    let stored = stored_ref(refs, &ref_id)?;
    let current = app_ref(client, &ref_id).await?;
    let shown = stored.shown;
    if current.is_some_and(|current| RefEntry { shown, ..current } == *stored) {
        return Ok(());
    }
    Err(format!("stale_ref: the app has numbered its elements anew and may mean another one by @{ref_id}; take a new snapshot"))
}

/// What the app means by a number, if it has shown a ref with it.
async fn app_ref(
    client: &ConnectorClient,
    ref_id: &str,
) -> Result<Option<RefEntry>, ConnectorError> {
    // The app counts the refs in the text it sends as shown. Without text, a
    // number that somebody remembers from an earlier run of it stays unknown.
    let command = json!({ "type": "get_cached_dom", "max_chars": 0, "window_id": window_id() });
    let dom = page_command(client, command).await?;
    Ok(serde_json::from_value(dom["refs"][ref_id].clone()).ok())
}

/// Run an action through the plugin's `interact`, so the CLI and MCP send the
/// page the same events and verify the same state.
async fn interact(
    client: &ConnectorClient,
    refs: &RefMap,
    mut command: Value,
) -> Result<Value, String> {
    // Plugins up to 0.17.12 know fewer actions, and scroll only a given target.
    let newer = match command["action"].as_str() {
        Some("scroll") if command["selector"].is_null() => Some("scroll without --selector"),
        action => action
            .filter(|action| ["check", "uncheck", "select", "scroll-into-view"].contains(action)),
    };
    if let Some(feature) = newer {
        require_newer_plugin(client, feature).await?;
    }
    command["type"] = json!("interact");
    command["window_id"] = json!(window_id());
    Ok(target_command(client, refs, command).await?)
}

/// One `interact` action that needs nothing but its element.
async fn act_on(
    client: &ConnectorClient,
    refs: &RefMap,
    action: &str,
    target: &str,
) -> Result<(), String> {
    let command = json!({ "action": action, "selector": target });
    print_json_result(interact(client, refs, command).await)
}

/// Click an element by ref or selector.
pub async fn click(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    act_on(client, refs, "click", target).await
}

/// Double-click an element.
pub async fn dblclick(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    act_on(client, refs, "double-click", target).await
}

/// Hover over an element.
pub async fn hover(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    act_on(client, refs, "hover", target).await
}

/// Drag an element to a target (`@ref`, CSS selector or "x,y").
pub async fn drag(
    client: &ConnectorClient,
    refs: &RefMap,
    source: &str,
    target: &str,
    steps: u32,
    duration_ms: u32,
    drag_strategy: &str,
) -> Result<(), String> {
    let mut command = json!({
        "action": "drag",
        "selector": source,
        "steps": steps.max(1),
        "duration_ms": duration_ms,
        "drag_strategy": drag_strategy,
    });
    let point = target
        .split_once(',')
        .and_then(|(x, y)| Some((x.trim().parse::<f64>().ok()?, y.trim().parse::<f64>().ok()?)));
    match point {
        Some((x, y)) => {
            command["target_x"] = json!(x);
            command["target_y"] = json!(y);
        }
        None => command["target_selector"] = json!(target),
    }
    print_json_result(interact(client, refs, command).await)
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
    let mut command = json!({ "type": "keyboard", "action": action, "window_id": window_id() });
    for (field, value) in [("selector", target), ("text", text), ("key", key)] {
        if let Some(value) = value {
            command[field] = json!(value);
        }
    }
    let result = target_command(client, refs, command).await;
    print_json_result(result.map_err(String::from))
}

/// Focus an element.
pub async fn focus(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    act_on(client, refs, "focus", target).await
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

/// Check a checkbox or switch. The plugin confirms the resulting state.
pub async fn check(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    act_on(client, refs, "check", target).await
}

/// Uncheck a checkbox or switch. The plugin confirms the resulting state.
pub async fn uncheck(client: &ConnectorClient, refs: &RefMap, target: &str) -> Result<(), String> {
    act_on(client, refs, "uncheck", target).await
}

/// Select option(s) in a <select>, each by value or else by label. The plugin
/// confirms the resulting selection.
pub async fn select(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
    values: &[String],
) -> Result<(), String> {
    let mut result = Err("invalid_arguments: select needs an option value or label".to_string());
    for (done, value) in values.iter().enumerate() {
        let command = json!({ "action": "select", "selector": target, "value": value });
        result = interact(client, refs, command).await;
        if let Err(error) = &mut result {
            if done > 0 {
                error.push_str(&format!(
                    "\nalready selected: {}",
                    values[..done].join(", ")
                ));
            }
            break;
        }
    }
    print_json_result(result)
}

/// Scroll a target or its nearest scrollable ancestor; without a target, the
/// container a user would scroll.
pub async fn scroll(
    client: &ConnectorClient,
    refs: &RefMap,
    direction: &str,
    amount: i32,
    target: Option<&str>,
) -> Result<(), String> {
    let mut command = json!({ "action": "scroll", "direction": direction, "distance": amount });
    if let Some(target) = target {
        command["selector"] = json!(target);
    }
    let mut result = interact(client, refs, command).await?;
    // `container`, `scrolledBy` and `position` are top-level fields here.
    if let Some(fields) = result.as_object_mut() {
        if let Some(Value::Object(moved)) = fields.remove("scroll") {
            fields.extend(moved);
        }
    }
    print_json_result(Ok(result))
}

/// Scroll an element into view.
pub async fn scroll_into_view(
    client: &ConnectorClient,
    refs: &RefMap,
    target: &str,
) -> Result<(), String> {
    act_on(client, refs, "scroll-into-view", target).await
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
    let script = match (prop, target) {
        ("title", _) => "document.title".to_string(),
        ("url", _) => "location.href".to_string(),
        ("count", None) => return Err("Usage: get count <selector>".to_string()),
        ("count", Some(target)) => {
            format!("document.querySelectorAll({}).length", js_string(target))
        }
        (_, None) => {
            return Err(
                "Usage: get <text|html|value|attr|box|styles> <@ref|selector> [name]".to_string(),
            )
        }
        (_, Some(target)) => {
            let action = property_js(prop, extra)?;
            // Not every command that prints refs can store them: `act --dom`, for
            // one, gets only their numbers. Those of a current plugin still mean
            // what they meant then, so it can say which elements they are.
            let mut from_app = RefMap::new();
            let missing = parse_ref(target).filter(|ref_id| !refs.contains_key(ref_id));
            if let Some(ref_id) = missing {
                if older_plugin(client).await?.is_none() {
                    let entry = app_ref(client, &ref_id).await?;
                    from_app.extend(entry.map(|entry| (ref_id, entry)));
                }
            }
            let refs = if from_app.is_empty() { refs } else { &from_app };
            build_resolve_and_act_script(target, refs, &action)?
        }
    };
    let result = page_result(exec_read_js(client, &script, 30_000).await?)?;
    match &result {
        Value::String(s) => println!("{s}"),
        _ => println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        ),
    }
    Ok(())
}

/// JS returning a property of `el`.
fn property_js(prop: &str, name: Option<&str>) -> Result<String, String> {
    Ok(match (prop, name) {
        ("text", _) => "return el.textContent.trim();".to_string(),
        ("html", _) => "return el.innerHTML;".to_string(),
        ("value", _) => r#"return el.value || el.getAttribute("aria-valuenow") || "";"#.to_string(),
        ("box", _) => "const r = el.getBoundingClientRect(); return { x: r.x, y: r.y, width: r.width, height: r.height };".to_string(),
        ("styles", None) => "const cs = getComputedStyle(el); const s = {}; for (let i = 0; i < cs.length; i++) { s[cs[i]] = cs.getPropertyValue(cs[i]); } return s;".to_string(),
        ("styles", Some(name)) => {
            // `backgroundColor` works too. An unknown name reads as "", which
            // would look like an empty value.
            let property = if name.starts_with("--") {
                name.to_string()
            } else {
                name.chars().fold(String::new(), |mut property, c| {
                    if c.is_ascii_uppercase() {
                        property.push('-');
                    }
                    property.push(c.to_ascii_lowercase());
                    property
                })
            };
            let property = js_string(&property);
            format!("if (!CSS.supports({property}, 'initial')) return {{ code: 'invalid_arguments', error: 'Unknown CSS property: ' + {property} }}; return getComputedStyle(el).getPropertyValue({property});")
        }
        ("attr", None) => return Err("Usage: get attr <@ref|selector> <name>".to_string()),
        ("attr", Some(name)) => format!("return el.getAttribute({});", js_string(name)),
        _ => return Err(format!("Unknown property: {prop}")),
    })
}

/// Wait for an element, by ref or selector, or for text, a URL and so on.
#[allow(clippy::too_many_arguments)]
pub async fn wait_for(
    client: &ConnectorClient,
    refs: &RefMap,
    selector: Option<&str>,
    text: Option<&str>,
    url: Option<&str>,
    load_state: Option<&str>,
    function: Option<&str>,
    selector_state: Option<&str>,
    timeout_ms: u64,
) -> Result<(), String> {
    if let Some(target) = selector {
        require_same_ref(client, refs, target).await?;
    }
    let mut cmd = json!({
        "type": "wait_for",
        "timeout": timeout_ms,
        "window_id": window_id(),
    });
    for (field, value) in [
        ("selector", selector),
        ("text", text),
        ("url", url),
        ("load_state", load_state),
        ("function", function),
        ("state", selector_state),
    ] {
        if let Some(value) = value {
            cmd[field] = json!(value);
        }
    }
    let mut result = page_command(client, cmd)
        .await
        .map_err(|error| page_silent_hint(error.into()))?;
    if result["found"] == json!(false) {
        // Plugins without typed outcomes report a timeout as a result.
        result["code"] = json!("condition_timeout");
        result["error"] = json!("Wait condition did not become true before the deadline");
        return Err(result.to_string());
    }
    print_json_result(Ok(result))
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
    // Plugins up to 0.17.12 do not know most of these. For check and uncheck
    // they look at `checked` only, and so turn off an ARIA switch that is on.
    let newer = [
        "double-click",
        "dblclick",
        "select",
        "check",
        "uncheck",
        "scroll-into-view",
    ];
    if let Some(action) = action.filter(|name| newer.contains(&name.replace('_', "-").as_str())) {
        require_newer_plugin(client, &format!("locator --action {action}")).await?;
    }
    let result = page_command(client, cmd).await;
    print_json_result(result.map_err(String::from))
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

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    #[tokio::test]
    async fn a_page_command_gets_the_time_it_may_take() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });
        let mut client = connector_client::ConnectorClient::new();
        client.connect("127.0.0.1", port).await.unwrap();

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let command = serde_json::json!({ "type": "wait_for", "timeout": 60_000 });
        let error = super::page_command(&client, command).await.unwrap_err();
        assert_eq!(error.code(), "outcome_unknown", "{error}");
        assert!(started.elapsed().as_secs() > 60, "{:?}", started.elapsed());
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
}
