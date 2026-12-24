//! Page actions: click, hover, scroll, drag, keyboard input, waits and locators.

use super::*;
use crate::bridge::PageScript;
use connector_client::outcome::ExecutionStatus;
use serde_json::json;

const ACTION_JS: &str = include_str!("../../js/action.js");
const CLICK_JS: &str = include_str!("../../js/click.js");
const DRAG_JS: &str = include_str!("../../js/drag.js");
const ELEMENT_STATE_JS: &str = include_str!("../../js/element-state.js");
const INPUT_JS: &str = include_str!("../../js/input.js");
const LOCATOR_JS: &str = include_str!("../../js/locator.js");
const SCROLL_JS: &str = include_str!("../../js/scroll.js");
const WAIT_JS: &str = include_str!("../../js/wait.js");

const ACTION_TIMEOUT_MS: u64 = 10_000;
/// Finding an element by role or name reads the whole page.
const LOCATOR_TIMEOUT_MS: u64 = 15_000;
/// The page scripts wait up to a second for an app to take an action over, so
/// they send nothing more this long before the caller gives up.
const VERIFY_MS: u64 = 1_000;

const STRATEGIES: &[&str] = &["css", "xpath", "text"];
const INTERACT_ACTIONS: &[&str] = &[
    "click",
    "double-click",
    "hover",
    "hover-off",
    "focus",
    "scroll",
    "scroll-into-view",
    "check",
    "uncheck",
    "select",
    "drag",
];
const DIRECTIONS: &[&str] = &["up", "down", "left", "right"];
/// Drag strategies understood by the injected drag script.
const DRAG_STRATEGIES: &[&str] = &["auto", "pointer", "html5dnd"];
const LOCATOR_ACTIONS: &[&str] = &[
    "click",
    "double-click",
    "hover",
    "focus",
    "fill",
    "type",
    "select",
    "check",
    "uncheck",
    "scroll-into-view",
    "text",
];
const WAIT_STATES: &[&str] = &[
    "attached", "detached", "visible", "hidden", "enabled", "editable",
];

// ============ Arguments ============

fn invalid_arguments(id: &str, message: impl Into<String>) -> Response {
    Response::not_dispatched(id.to_string(), "invalid_arguments", message)
}

fn one_of(what: &str, value: &str, known: &[&'static str]) -> Result<&'static str, String> {
    known
        .iter()
        .copied()
        .find(|name| *name == value)
        .ok_or_else(|| {
            format!(
                "Unknown {what} '{value}': expected one of {}",
                known.join(", ")
            )
        })
}

fn given(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

pub(super) fn validate_drag_strategy(drag_strategy: &str) -> Result<&'static str, String> {
    one_of("drag strategy", drag_strategy, DRAG_STRATEGIES)
}

/// `double_click` and `dblclick` are other names of `double-click`.
fn action_name(what: &str, action: &str, known: &[&'static str]) -> Result<&'static str, String> {
    let name = match action {
        "dblclick" => "double-click".to_string(),
        other => other.replace('_', "-"),
    };
    one_of(what, &name, known).or_else(|_| one_of(what, action, known))
}

/// The keyboard event flags for the names of modifier keys.
fn modifier_flags(modifiers: Option<&[String]>) -> Result<serde_json::Value, String> {
    let mut flags = serde_json::Map::new();
    for modifier in modifiers.unwrap_or_default() {
        let flag = match modifier.to_lowercase().as_str() {
            "ctrl" | "control" => "ctrlKey",
            "shift" => "shiftKey",
            "alt" | "option" => "altKey",
            "meta" | "cmd" | "command" => "metaKey",
            _ => {
                return Err(format!(
                    "Unknown modifier '{modifier}': expected one of ctrl, shift, alt, meta"
                ));
            }
        };
        flags.insert(flag.into(), true.into());
    }
    Ok(flags.into())
}

/// Page code that is true once the document reached `load_state`.
fn load_state_check(load_state: &str) -> Result<&'static str, String> {
    match load_state.to_ascii_lowercase().as_str() {
        "domcontentloaded" | "interactive" => Ok("document.readyState !== 'loading'"),
        "load" | "complete" => Ok("document.readyState === 'complete'"),
        "networkidle" => Err("Load state networkidle is not supported, because the connector does not count network requests. Use domcontentloaded or load, or wait for what the requests bring: selector, text or fn".into()),
        _ => Err(format!(
            "Unknown load state '{load_state}': expected domcontentloaded or load"
        )),
    }
}

/// Page code that binds `late`, which is true once an action sent now with this
/// timeout has no time left, and that then returns before it did anything. The
/// system can hold a script back in a hidden page; input that goes out after
/// the caller gave up, and perhaps tried again, would happen twice.
fn deadline_code(timeout_ms: u64) -> String {
    let deadline = now_ms() + timeout_ms - VERIFY_MS;
    format!(
        "const late = () => (window.__CONNECTOR_BOOTSTRAP__?.now ?? Date.now)() >= {deadline};
        if (late()) return {{ code: 'execution_timeout', error: 'The page got to this action only when its time was up, so nothing was sent', dispatched: false }};"
    )
}

// ============ Targets ============

/// Page code that binds `{var}` to the element an action is about and
/// `{var}Match` to how it was chosen, or returns a failure in which `what`
/// names the element. `Err` as for [`cached_ref`].
async fn target_code(
    state: &PluginState,
    window_id: &str,
    selector: &str,
    strategy: &str,
    var: &str,
    what: &str,
) -> Result<String, String> {
    if parse_ref(selector).is_some() {
        let block = resolver_block(state, window_id, selector, var).await?;
        return Ok(format!("const {var}Match = {{}}; {block}"));
    }
    let (selector, strategy) = (js_string(selector), js_string(strategy));
    let missing = js_string(&format!("{what} not found"));
    Ok(format!(
        "const {var}Match = ({TEXT_JS}).pick({selector}, {strategy});
        if ({var}Match.error) return {var}Match;
        const {var} = {var}Match.el;
        if (!{var}) return {{ code: 'target_not_found', error: {missing}, selector: {selector}, dispatched: false }};"
    ))
}

/// [`target_code`] for the element at a point of the viewport.
fn point_code(x: f64, y: f64, var: &str) -> String {
    format!(
        "const {var}Match = {{}};
        const {var} = document.elementFromPoint({x}, {y});
        if (!{var}) return {x} < 0 || {y} < 0 || {x} >= window.innerWidth || {y} >= window.innerHeight
            ? {{ code: 'not_actionable', reason: 'outside_viewport', error: 'The point ({x}, {y}) is outside the viewport', dispatched: false }}
            : {{ code: 'target_not_found', error: 'No element at ({x}, {y})', dispatched: false }};"
    )
}

/// Outcome of one of the connector's own page actions. One that found the
/// state it was asked for says `changed: false`: it dispatched nothing.
fn action_outcome(result: serde_json::Value, effect_scope: &str) -> ExecutionOutcome {
    if let Some(failure) = page_failure(&result) {
        return failure;
    }
    if result.get("changed") == Some(&false.into()) {
        return ExecutionOutcome::completed(result, EffectStatus::None);
    }
    let mut outcome = ExecutionOutcome::completed(result, EffectStatus::Confirmed);
    outcome.effect_scope = Some(effect_scope.into());
    outcome
}

// ============ Mouse and state ============

#[allow(clippy::too_many_arguments)]
pub async fn interact(
    id: &str,
    action: &str,
    selector: Option<&str>,
    strategy: &str,
    x: Option<f64>,
    y: Option<f64>,
    direction: Option<&str>,
    distance: Option<f64>,
    value: Option<&str>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let name = match action_name("action", action, INTERACT_ACTIONS)
        .and_then(|name| one_of("strategy", strategy, STRATEGIES).map(|_| name))
    {
        Ok(name) => name,
        Err(error) => return invalid_arguments(id, error),
    };
    let selector = given(selector);
    let point = x.zip(y).filter(|_| selector.is_none());
    let call = match name {
        "click" | "double-click" | "hover" => {
            let count = match name {
                "hover" => 0,
                "click" => 1,
                _ => 2,
            };
            let at = point.map(|(x, y)| json!({"x": x, "y": y}));
            let options = json!({"count": count, "at": at});
            format!("({CLICK_JS})(el, {{ ...{options}, late }})")
        }
        "select" if value.is_none() => {
            return invalid_arguments(id, "select needs value: the option's value or label");
        }
        "focus" | "select" => {
            let options = json!({"action": name, "text": value});
            format!("({INPUT_JS})(el, {{ ...{options}, late }}, {CLICK_JS})")
        }
        "scroll" => {
            let distance = distance.unwrap_or(300.0);
            let (dx, dy) = match one_of("direction", direction.unwrap_or("down"), DIRECTIONS) {
                Ok("up") => (0.0, -distance),
                Ok("left") => (-distance, 0.0),
                Ok("right") => (distance, 0.0),
                Ok(_) => (0.0, distance),
                Err(error) => return invalid_arguments(id, error),
            };
            format!("{{ scroll: ({SCROLL_JS})(el, {dx}, {dy}) }}")
        }
        _ => format!("({ACTION_JS})(el, {{ action: '{name}', late }}, {CLICK_JS})"),
    };
    let target = match (selector, point) {
        (Some(selector), _) => {
            match target_code(state, window_id, selector, strategy, "el", "Element").await {
                Ok(code) => code,
                Err(error) => {
                    return Response::not_dispatched(id.to_string(), "ref_not_cached", error);
                }
            }
        }
        (None, Some((x, y))) => point_code(x, y, "el"),
        // Without a target the container that a user would scroll moves.
        (None, None) if name == "scroll" => "const el = null, elMatch = {};".into(),
        (None, None) => {
            return invalid_arguments(id, format!("{action} needs a selector, or x and y"));
        }
    };
    let deadline = deadline_code(ACTION_TIMEOUT_MS);
    let script = format!(
        r#"(async () => {{
            {deadline}
            {target}
            const report = await {call};
            const matchCount = elMatch.count > 1 ? elMatch.count : undefined;
            if (report.error) return {{ ...report, matchCount }};
            const rect = el ? el.getBoundingClientRect() : null;
            return {{
                ...report,
                action: "{action}",
                tag: el ? el.tagName.toLowerCase() : undefined,
                rect: rect ? {{ x: rect.x, y: rect.y, width: rect.width, height: rect.height }} : undefined,
                matchCount,
                warning: [elMatch.warning, report.warning].filter(Boolean).join('; ') || undefined,
            }};
        }})()"#
    );
    match bridge
        .execute_js_for_window_typed(&script, ACTION_TIMEOUT_MS, window_id)
        .await
    {
        Ok(result) => {
            Response::with_outcome(id.to_string(), action_outcome(result, "ui_event_dispatch"))
        }
        Err(e) => Response::outcome_error(id.to_string(), bridge_error_outcome(e)),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn drag(
    id: &str,
    selector: Option<&str>,
    strategy: &str,
    x: Option<f64>,
    y: Option<f64>,
    target_selector: Option<&str>,
    target_x: Option<f64>,
    target_y: Option<f64>,
    steps: u32,
    duration_ms: u32,
    drag_strategy: &str,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let drag_strategy = match one_of("strategy", strategy, STRATEGIES)
        .and_then(|_| validate_drag_strategy(drag_strategy))
    {
        Ok(drag_strategy) => drag_strategy,
        Err(error) => return invalid_arguments(id, error),
    };
    let (source, from) = (given(selector), x.zip(y));
    let (target, end) = (given(target_selector), target_x.zip(target_y));
    if source.is_none() && from.is_none() {
        return invalid_arguments(id, "drag needs a source: a selector, or x and y");
    }
    if target.is_none() && end.is_none() {
        return invalid_arguments(
            id,
            "drag needs a target: target_selector, or target_x and target_y",
        );
    }
    let mut ends = Vec::new();
    for (selector, point, var, what) in [
        (source, from, "el", "Drag source"),
        (target, None, "target", "Drop target"),
    ] {
        ends.push(match (selector, point) {
            (Some(selector), _) => {
                match target_code(state, window_id, selector, strategy, var, what).await {
                    Ok(code) => code,
                    Err(error) => {
                        return Response::not_dispatched(id.to_string(), "ref_not_cached", error);
                    }
                }
            }
            (None, Some((x, y))) => point_code(x, y, var),
            (None, None) => format!("const {var} = null, {var}Match = {{}};"),
        });
    }
    let options = json!({
        "steps": steps.max(1),
        "durationMs": duration_ms,
        "dragStrategy": drag_strategy,
        "from": from.filter(|_| source.is_none()).map(|(x, y)| json!({"x": x, "y": y})),
    });
    let (end_x, end_y) = end.unwrap_or_default();
    let timeout_ms = u64::from(duration_ms) + ACTION_TIMEOUT_MS;
    let deadline = deadline_code(timeout_ms);
    let script = format!(
        r#"(async () => {{
            {deadline}
            {ends}
            const report = await ({DRAG_JS})(el, {end_x}, {end_y}, {{ ...{options}, target, late }}, {CLICK_JS});
            const several = match => match.count > 1 ? match.count : undefined;
            return {{
                ...report,
                matchCount: several(elMatch),
                targetMatchCount: several(targetMatch),
                warning: [elMatch.warning, targetMatch.warning, report.warning].filter(Boolean).join('; ') || undefined,
            }};
        }})()"#,
        ends = ends.join("\n"),
    );
    match bridge
        .execute_js_for_window_typed(&script, timeout_ms, window_id)
        .await
    {
        Ok(result) => {
            Response::with_outcome(id.to_string(), action_outcome(result, "ui_event_dispatch"))
        }
        Err(e) => Response::outcome_error(id.to_string(), bridge_error_outcome(e)),
    }
}

// ============ Keyboard ============

/// Types, fills or presses keys. With a selector the target is resolved and
/// focused first (the same path as the locator and act-and-verify), which is
/// what Monaco and other focus-driven editors need; without one, keys go to
/// the focused element.
#[allow(clippy::too_many_arguments)]
pub async fn keyboard(
    id: &str,
    action: &str,
    selector: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
    modifiers: Option<&[String]>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let selector = given(selector);
    if selector.is_none() && action == "type" {
        let options = match input_options(action, text, key, modifiers) {
            Ok(options) => options,
            Err(error) => return invalid_arguments(id, error),
        };
        return execute_input(id, FOCUSED, &options, window_id, bridge).await;
    }
    targeted_input(
        id, action, selector, text, key, modifiers, window_id, bridge, state,
    )
    .await
}

/// Page code for the target of keys without a selector.
const FOCUSED: &str = "const el = document.activeElement, matchCount = undefined;";

/// The options of input.js, checked.
fn input_options(
    action: &str,
    text: Option<&str>,
    key: Option<&str>,
    modifiers: Option<&[String]>,
) -> Result<serde_json::Value, String> {
    let action = one_of("keyboard action", action, &["type", "press", "fill"])?;
    if action != "press" && text.is_none() {
        return Err(format!("{action} needs text"));
    }
    Ok(json!({
        "action": action,
        "text": text.unwrap_or_default(),
        "key": key.unwrap_or("Enter"),
        "modifiers": modifier_flags(modifiers)?,
    }))
}

async fn execute_input(
    id: &str,
    target: &str,
    options: &serde_json::Value,
    window_id: &str,
    bridge: &Bridge,
) -> Response {
    let deadline = deadline_code(ACTION_TIMEOUT_MS);
    let script = format!(
        "(async () => {{ {deadline} {target} return {{ ...await ({INPUT_JS})(el, {{ ...{options}, late }}, {CLICK_JS}), matchCount }}; }})()"
    );
    match bridge
        .execute_js_for_window_typed(&script, ACTION_TIMEOUT_MS, window_id)
        .await
    {
        Ok(result) => {
            let scope = if options["action"] == "press" {
                "ui_event_dispatch"
            } else {
                "dom_input"
            };
            Response::with_outcome(id.to_string(), action_outcome(result, scope))
        }
        Err(error) => Response::outcome_error(id.to_string(), bridge_error_outcome(error)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn targeted_input(
    id: &str,
    action: &str,
    selector: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
    modifiers: Option<&[String]>,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let mut options = match input_options(action, text, key, modifiers) {
        Ok(options) => options,
        Err(error) => return invalid_arguments(id, error),
    };
    let Some(selector) = given(selector) else {
        if action != "press" {
            let message = format!("{action} needs a selector for the field it writes to");
            return invalid_arguments(id, message);
        }
        return execute_input(id, FOCUSED, &options, window_id, bridge).await;
    };
    let target = match target_code(state, window_id, selector, "css", "el", "Input target").await {
        Ok(code) => code,
        Err(error) => return Response::not_dispatched(id.to_string(), "ref_not_cached", error),
    };
    options["resolvedVia"] = match cached_ref(state, window_id, selector).await {
        Ok(Some((ref_id, entry, _, age_ms))) => json!({
            "kind": "ref",
            "ref": ref_id,
            "snapshotAgeMs": age_ms,
            "snapshotRole": entry.role,
            "snapshotName": entry.name,
        }),
        _ => json!({"kind": "selector", "selector": selector}),
    };
    // Text must not end up in the wrong one of several fields.
    let target = format!(
        "{target}
        const matchCount = elMatch.count > 1 ? elMatch.count : undefined;
        if (matchCount && !elMatch.only) return {{ code: 'ambiguous_target', error: matchCount + ' elements match, and not exactly one of them is visible', count: matchCount, dispatched: false }};"
    );
    execute_input(id, &target, &options, window_id, bridge).await
}

// ============ Waits ============

#[allow(clippy::too_many_arguments)]
pub async fn wait_for(
    id: &str,
    selector: Option<&str>,
    strategy: &str,
    text: Option<&str>,
    url: Option<&str>,
    load_state: Option<&str>,
    function: Option<&str>,
    selector_state: Option<&str>,
    timeout: u64,
    window_id: &str,
    bridge: &Bridge,
    state: &PluginState,
) -> Response {
    let script = match build_wait_script(
        selector,
        strategy,
        text,
        url,
        load_state,
        function,
        selector_state,
        timeout,
        window_id,
        state,
    )
    .await
    {
        Ok(script) => script,
        Err(e) => {
            return Response::outcome_error(id.to_string(), ExecutionOutcome::not_dispatched(e));
        }
    };

    let request_id = uuid::Uuid::new_v4().to_string();
    let mut outcome = match bridge
        .execute_page_script(
            &script,
            timeout.saturating_add(2000),
            window_id,
            &request_id,
            None,
        )
        .await
    {
        Ok(result) => wait_outcome(result),
        // Native delivery compiles the condition with the script around it.
        Err(BridgeError::ExecutionFailed { error, .. })
            if error.contains(crate::bridge::PAGE_SCRIPT_SYNTAX) =>
        {
            return invalid_arguments(
                id,
                "fn is neither an expression nor a function body that parses",
            );
        }
        Err(error) => bridge_error_outcome(error),
    };
    // Only the caller's function can change the page.
    outcome.effect = match function {
        Some(_) if outcome.execution != ExecutionStatus::NotDispatched => EffectStatus::Possible,
        _ => EffectStatus::None,
    };
    let timed_out = outcome
        .error
        .as_ref()
        .is_some_and(|error| error.code == "condition_timeout");
    if timed_out && function.is_some() && bridge.eval_blocked(window_id).await == Some(true) {
        outcome.warnings.push(
            "The page CSP blocks eval: a condition with several statements needs an explicit `return`"
                .into(),
        );
    }
    Response::with_outcome(id.to_string(), outcome)
}

#[allow(clippy::too_many_arguments)]
async fn build_wait_script(
    selector: Option<&str>,
    strategy: &str,
    text: Option<&str>,
    url: Option<&str>,
    load_state: Option<&str>,
    function: Option<&str>,
    selector_state: Option<&str>,
    timeout: u64,
    window_id: &str,
    state: &PluginState,
) -> Result<PageScript, WorkflowError> {
    let invalid = |error: String| WorkflowError::new("invalid_arguments", "validating", error);
    one_of("strategy", strategy, STRATEGIES).map_err(invalid)?;
    let mut setup = String::new();
    let mut checks = Vec::new();

    if let Some(selector) = given(selector) {
        let selector_state = selector_state.unwrap_or("attached").to_ascii_lowercase();
        let selector_state = one_of("state", &selector_state, WAIT_STATES).map_err(invalid)?;
        let cached = cached_ref(state, window_id, selector)
            .await
            .map_err(|error| WorkflowError::new("ref_not_cached", "resolving", error))?;
        checks.push(match cached {
            Some((ref_id, entry, _, _)) => {
                let block = ref_resolver_block("waitEl", &ref_id, &entry);
                format!("(() => {{ {block} return elementState(waitEl, '{selector_state}'); }})()")
            }
            None => {
                setup = format!(
                    "const pick = () => connectorText.pick({}, '{strategy}');
                    const now = pick();
                    if (now.error) return {{ found: false, ...now }};",
                    js_string(selector)
                );
                format!("elementState(pick().el, '{selector_state}')")
            }
        });
    }
    if let Some(text) = given(text) {
        checks.push(format!("connectorText.has({})", js_string(text)));
    }
    if let Some(pattern) = given(url) {
        checks.push(format!("globMatch(location.href, {})", js_string(pattern)));
    }
    if let Some(load_state) = given(load_state) {
        checks.push(load_state_check(load_state).map_err(invalid)?.into());
    }
    let function = given(function);
    if function.is_some() {
        checks.push("(await holds())".into());
    }
    if checks.is_empty() {
        return Err(invalid(
            "Provide selector, text, url, loadState, or fn to wait for".into(),
        ));
    }
    let checks = checks.join(" && ");
    let script = |condition: &str| {
        format!(
            r#"(() => {{
            const connectorText = {TEXT_JS};
            const elementState = {ELEMENT_STATE_JS};
            const globMatch = (value, pattern) => {{
                const escaped = String(pattern).replace(/[.+^${{}}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*').replace(/\?/g, '.');
                return new RegExp('^' + escaped + '$').test(String(value));
            }};
            {condition}
            const holds = async () => {{
                const value = await condition();
                return !!(typeof value === 'function' ? await value() : value);
            }};
            {setup}
            return ({WAIT_JS})(async () => !!({checks}), {timeout});
        }})()"#
        )
    };
    let Some(function) = function else {
        return Ok(PageScript::trusted(&script("const condition = null;")));
    };
    // Compiled once, not on each poll.
    let compiled = format!(
        "let condition;
            try {{ condition = ({EVAL_JS})({}); }}
            catch (error) {{ return {{ found: false, code: error.name === 'EvalError' ? 'csp_blocks_eval' : 'invalid_arguments', error: 'fn does not compile: ' + error.message, dispatched: false }}; }}",
        js_string(function)
    );
    let expression = function.trim_end().trim_end_matches(';');
    Ok(PageScript::with_inline(
        script(&compiled),
        vec![
            script(&format!(
                "const condition = async () => (\n{expression}\n);"
            )),
            script(&format!(
                "const condition = async () => {{\n{function}\n}};"
            )),
        ],
    ))
}

pub(super) fn wait_outcome(result: serde_json::Value) -> ExecutionOutcome {
    let flag = |name: &str| result.get(name).and_then(|value| value.as_bool());
    let text = |name: &str| result.get(name).and_then(|value| value.as_str());
    if flag("found") == Some(true) {
        let mut outcome = ExecutionOutcome::completed(result, EffectStatus::None);
        outcome.verification = VerificationStatus::Passed;
        return outcome;
    }
    let code = text("code").unwrap_or(match flag("timeout") {
        Some(true) => "condition_timeout",
        _ => "observation_failed",
    });
    let message = text("error").unwrap_or("Wait condition did not become true before the deadline");
    let error = WorkflowError::new(code, "verifying", message);
    if flag("dispatched") == Some(false) {
        let mut outcome = ExecutionOutcome::not_dispatched(error);
        outcome.data = result;
        return outcome;
    }
    let mut outcome = ExecutionOutcome::completed(result, EffectStatus::None);
    outcome.verification = VerificationStatus::Failed;
    outcome.error = Some(error);
    outcome
}

// ============ Locators ============

#[allow(clippy::too_many_arguments)]
pub async fn locator(
    id: &str,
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
    window_id: &str,
    bridge: &Bridge,
) -> Response {
    let filters = [role, text, label, placeholder, alt, title, test_id, name];
    if filters.into_iter().all(|filter| given(filter).is_none()) {
        return invalid_arguments(
            id,
            "Provide one locator: role, name, text, label, placeholder, alt, title, or testid",
        );
    }
    let action = match action
        .map(|action| action_name("locator action", action, LOCATOR_ACTIONS))
        .transpose()
    {
        Ok(action) => action,
        Err(error) => return invalid_arguments(id, error),
    };
    if let Some(action @ ("fill" | "type" | "select")) = action
        && value.is_none()
    {
        return invalid_arguments(id, format!("{action} needs value"));
    }

    let only_reads = matches!(action, None | Some("text"));
    let query = json!({
        "role": role,
        "text": text,
        "label": label,
        "placeholder": placeholder,
        "alt": alt,
        "title": title,
        "testId": test_id,
        "name": name,
        "exact": exact,
        "first": first,
        "last": last,
        "nth": nth,
        "action": action,
        "value": value,
    });
    let deadline = deadline_code(LOCATOR_TIMEOUT_MS);
    let script = format!(
        "(() => {{ {deadline} return ({LOCATOR_JS})({{ ...{query}, late }}, {INPUT_JS}, {CLICK_JS}, {ACTION_JS}); }})()"
    );

    match bridge
        .execute_js_for_window_typed(&script, LOCATOR_TIMEOUT_MS, window_id)
        .await
    {
        Ok(result) => {
            let scope = match action {
                Some("fill" | "type" | "select") => "dom_input",
                _ => "ui_event_dispatch",
            };
            let mut outcome = action_outcome(result, scope);
            if only_reads {
                outcome.effect = EffectStatus::None;
                outcome.effect_scope = None;
            }
            Response::with_outcome(id.to_string(), outcome)
        }
        Err(e) => {
            let mut outcome = bridge_error_outcome(e);
            if only_reads {
                read_only_outcome(&mut outcome);
            }
            Response::outcome_error(id.to_string(), outcome)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{run_native_harness, test_native_scripts, test_page_message};
    use serde_json::Value;

    fn isolated_state() -> PluginState {
        let name = format!("connector-interact-{}", uuid::Uuid::new_v4());
        PluginState::new(std::env::temp_dir().join(name)).unwrap()
    }

    /// Page code that stops its clock at `now`, however long node takes to start.
    fn clock(now: u64) -> String {
        format!("window.__CONNECTOR_BOOTSTRAP__ = {{ now: () => {now} }};")
    }

    /// Runs a WebSocket command against a page that answers every script with
    /// `result`: those scripts, and the outcome.
    async fn send(request: &Value, result: &Value) -> (Vec<String>, ExecutionOutcome) {
        send_to(request, json!({ "result": result })).await
    }

    /// [`send`] to a page that gives any `answer`.
    async fn send_to(request: &Value, mut answer: Value) -> (Vec<String>, ExecutionOutcome) {
        let state = isolated_state();
        let (bridge, mut scripts) = crate::bridge::test_queued_bridge().await;
        let command = serde_json::from_value(request.clone()).unwrap();
        let call = crate::server::handle_command("ws".into(), command, &bridge, None, &state);
        tokio::pin!(call);
        let mut sent = Vec::new();
        let response = loop {
            tokio::select! {
                response = &mut call => break response,
                Some(script) = scripts.recv() => {
                    let script: Value = serde_json::from_str(&script).unwrap();
                    sent.push(script["script"].as_str().unwrap().to_owned());
                    answer["id"] = script["id"].clone();
                    test_page_message(&bridge, answer.clone()).await;
                }
            }
        };
        assert_eq!(state.workflow.resources.quarantined(), 0, "{request}");
        (sent, response.into_outcome("webview_interact"))
    }

    #[tokio::test]
    async fn wrong_arguments_are_refused_by_name_before_anything_runs() {
        for (request, named) in [
            (
                json!({"type":"interact","action":"bogus","selector":"#a"}),
                "'bogus': expected one of click, double-click",
            ),
            (
                json!({"type":"interact","action":"click","selector":"#a","strategy":"regex"}),
                "css, xpath, text",
            ),
            (
                json!({"type":"interact","action":"click"}),
                "click needs a selector, or x and y",
            ),
            (
                json!({"type":"interact","action":"click","selector":" ","x":1}),
                "click needs a selector, or x and y",
            ),
            (
                json!({"type":"interact","action":"select","selector":"#a"}),
                "select needs value",
            ),
            (
                json!({"type":"interact","action":"scroll","direction":"sideways"}),
                "up, down, left, right",
            ),
            (
                json!({"type":"interact","action":"drag","target_selector":"#b"}),
                "drag needs a source",
            ),
            (
                json!({"type":"interact","action":"drag","selector":"#a","target_x":4}),
                "drag needs a target",
            ),
            (
                json!({"type":"interact","action":"drag","selector":"#a","target_selector":"#b","drag_strategy":"html5"}),
                "auto, pointer, html5dnd",
            ),
            (
                json!({"type":"keyboard","action":"click","selector":"#a"}),
                "type, press, fill",
            ),
            (
                json!({"type":"keyboard","action":"fill","text":"a"}),
                "fill needs a selector",
            ),
            (
                json!({"type":"keyboard","action":"fill","selector":"#a"}),
                "fill needs text",
            ),
            (
                json!({"type":"keyboard","action":"press","key":"a","modifiers":["ctrl","hyper"]}),
                "'hyper': expected one of ctrl, shift, alt, meta",
            ),
            (json!({"type":"wait_for"}), "Provide selector, text"),
            (
                json!({"type":"wait_for","selector":"#a","state":"gone"}),
                "attached, detached, visible, hidden",
            ),
            (
                json!({"type":"wait_for","load_state":"networkidle"}),
                "Use domcontentloaded or load",
            ),
            (
                json!({"type":"wait_for","load_state":"idle"}),
                "expected domcontentloaded or load",
            ),
            (
                json!({"type":"locator","text":" "}),
                "Provide one locator: role, name",
            ),
            (
                json!({"type":"locator","role":"button","action":"tap"}),
                "scroll-into-view, text",
            ),
            (
                json!({"type":"locator","role":"textbox","action":"fill"}),
                "fill needs value",
            ),
        ] {
            let (sent, outcome) = send(&request, &Value::Null).await;
            assert!(sent.is_empty(), "{request}");
            assert_eq!(
                outcome.execution,
                ExecutionStatus::NotDispatched,
                "{request}"
            );
            let error = outcome.error.unwrap();
            assert_eq!(error.code, "invalid_arguments", "{request}");
            assert!(error.message.contains(named), "{request}: {error}");
        }
        for other_name in [
            "dblclick",
            "double_click",
            "double-click",
            "scroll_into_view",
        ] {
            let request = json!({"type":"interact","action":other_name,"selector":"#a"});
            let (sent, outcome) = send(&request, &json!({"dispatched": true})).await;
            assert_eq!((sent.len(), outcome.error), (1, None), "{request}");
        }
    }

    #[tokio::test]
    async fn a_ref_the_plugin_does_not_know_is_not_called_stale() {
        for request in [
            json!({"type":"interact","action":"click","selector":"@e9"}),
            json!({"type":"interact","action":"drag","selector":"@e9","target_selector":"#b"}),
            json!({"type":"interact","action":"drag","selector":"#a","target_selector":"@e9"}),
            json!({"type":"keyboard","action":"fill","selector":"@e9","text":"a"}),
            json!({"type":"wait_for","selector":"@e9"}),
        ] {
            let (sent, outcome) = send(&request, &Value::Null).await;
            assert!(sent.is_empty(), "{request}");
            assert_eq!(outcome.execution, ExecutionStatus::NotDispatched);
            assert_eq!(outcome.error.unwrap().code, "ref_not_cached", "{request}");
        }
    }

    #[tokio::test]
    async fn text_goes_to_the_only_match_or_the_only_visible_one() {
        let request = json!({"type":"keyboard","action":"fill","selector":".field","text":"a"});
        let start = clock(now_ms());
        let (scripts, _) = send(&request, &json!({})).await;
        let fill = PageScript::trusted(&scripts[0]);
        // The fields are detached, so the script ends once it has chosen one.
        let cases = [
            ("several", json!([true, true])),
            ("hidden", json!([false, false])),
            ("one-visible", json!([false, true, false])),
            ("single", json!([false])),
        ]
        .map(|(name, fields)| {
            let page = format!(
                "window.document = {{ querySelectorAll: () => {fields}.map(shown => (
                    {{ isConnected: false, getClientRects: () => shown ? [1] : [] }})) }};"
            );
            let mut scripts = vec![start.clone(), page];
            scripts.extend(test_native_scripts(&fill, name, Some("reply")));
            json!({"id": name, "strings": true, "scripts": scripts})
        });
        let Some(out) = run_native_harness(&json!(cases)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for (name, code) in [
            ("several", "ambiguous_target"),
            ("hidden", "ambiguous_target"),
            ("one-visible", "target_changed"),
            ("single", "target_changed"),
        ] {
            let result = &out[name]["result"];
            assert_eq!(result["code"], code, "{name}: {out}");
            assert_eq!(result["dispatched"], false, "{name}: {out}");
        }
        assert_eq!(out["one-visible"]["result"]["matchCount"], 3);
    }

    #[tokio::test]
    async fn a_page_that_gets_to_an_action_too_late_sends_nothing() {
        // Each action with the time that the bridge gives it.
        let actions = [
            (
                10_000,
                json!({"type":"interact","action":"click","selector":"#a"}),
            ),
            (
                10_000,
                json!({"type":"interact","action":"check","selector":"#a"}),
            ),
            (
                10_000,
                json!({"type":"interact","action":"select","selector":"#a","value":"b"}),
            ),
            (
                12_000,
                json!({"type":"interact","action":"drag","selector":"#a","target_selector":"#b","duration_ms":2_000}),
            ),
            (
                10_000,
                json!({"type":"keyboard","action":"fill","selector":"#a","text":"b"}),
            ),
            (
                10_000,
                json!({"type":"keyboard","action":"press","key":"Enter"}),
            ),
            (
                15_000,
                json!({"type":"locator","role":"button","action":"click"}),
            ),
        ];
        let mut cases = Vec::new();
        for (time_ms, request) in &actions {
            let before = now_ms();
            let (sent, _) = send(request, &json!({})).await;
            let after = now_ms();
            // The helpers look again right before they send their first event, and
            // click.js finds what the page renders anew.
            assert!(sent[0].contains(", late }"), "{request}");
            assert!(sent[0].contains("function connectorClick"), "{request}");
            let (_, end) = sent[0].split_once("Date.now)() >= ").unwrap();
            let end: u64 = end.split_once(';').unwrap().0.parse().unwrap();
            // An action has its time but for the last second.
            let asked = end + VERIFY_MS - time_ms;
            assert!((before..=after).contains(&asked), "{request}: {end}");
            for (page, now) in [("early", end - 1), ("late", end)] {
                let mut scripts = vec![clock(now), "window.__CONNECTOR_SEMANTIC__ = {};".into()];
                let action = PageScript::trusted(&sent[0]);
                scripts.extend(test_native_scripts(&action, page, Some("reply")));
                let id = format!("{page} {request}");
                cases.push(json!({"id": id, "strings": true, "scripts": scripts}));
            }
        }
        let Some(out) = run_native_harness(&json!(cases)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for (_, request) in actions {
            // The page has no document, on which a script that goes on fails.
            let early = out[format!("early {request}")].to_string();
            assert!(early.contains("document"), "{request}: {early}");
            let late = &out[format!("late {request}")]["result"];
            assert_eq!(late["code"], "execution_timeout", "{request}: {late}");
            assert_eq!(late["dispatched"], false, "{request}: {late}");
        }
    }

    #[tokio::test]
    async fn a_failure_in_the_page_is_a_definite_failure_of_every_action() {
        for request in [
            json!({"type":"interact","action":"click","selector":"#a"}),
            json!({"type":"interact","action":"drag","selector":"#a","target_selector":"#b"}),
            json!({"type":"keyboard","action":"fill","selector":"#a","text":"a"}),
            json!({"type":"locator","role":"button","action":"click"}),
        ] {
            let refused = json!({"code":"not_actionable","reason":"outside_viewport","error":"x","dispatched":false});
            let (_, outcome) = send(&request, &refused).await;
            assert_eq!(
                outcome.execution,
                ExecutionStatus::NotDispatched,
                "{request}"
            );
            let error = outcome.error.unwrap();
            assert_eq!(error.code, "not_actionable");
            assert_eq!(error.reason.as_deref(), Some("outside_viewport"));
            for (reported, effect) in [
                ("none", EffectStatus::None),
                ("possible", EffectStatus::Possible),
            ] {
                let failed = json!({"code":"postcondition_failed","error":"x","dispatched":true,"effect":reported});
                let (_, outcome) = send(&request, &failed).await;
                assert_eq!(outcome.execution, ExecutionStatus::Failed, "{request}");
                assert_eq!(outcome.effect, effect, "{request}");
                assert_eq!(outcome.data, failed, "{request}");
            }
        }
    }

    #[tokio::test]
    async fn an_action_that_had_nothing_to_do_has_no_effect() {
        for request in [
            json!({"type":"interact","action":"check","selector":"#a"}),
            json!({"type":"locator","role":"checkbox","action":"check"}),
        ] {
            let result = json!({"checked": true, "changed": false});
            let (_, kept) = send(&request, &result).await;
            assert_eq!((kept.effect, kept.effect_scope), (EffectStatus::None, None));
            assert_eq!(kept.data, result);
            let (_, changed) = send(&request, &json!({"checked": true, "changed": true})).await;
            assert_eq!(changed.effect, EffectStatus::Confirmed);
            assert_eq!(changed.effect_scope.as_deref(), Some("ui_event_dispatch"));
        }
    }

    #[tokio::test]
    async fn a_failed_locator_that_only_reads_has_no_effect() {
        for (action, effect) in [
            (Value::Null, EffectStatus::None),
            (json!("text"), EffectStatus::None),
            (json!("click"), EffectStatus::Possible),
        ] {
            let request = json!({"type":"locator","role":"button","action":action});
            let lost = json!({"error": "the page went away", "effect": "possible"});
            let (_, outcome) = send_to(&request, lost).await;
            assert_eq!(outcome.execution, ExecutionStatus::Failed, "{request}");
            assert_eq!(outcome.effect, effect, "{request}");
        }
    }

    #[tokio::test]
    async fn wait_conditions_are_awaited_and_run_once_per_poll() {
        let state = isolated_state();
        let mut cases = Vec::new();
        for (name, function) in [
            ("promise", "Promise.resolve(false)"),
            ("async-function", "async () => false"),
            (
                "throws",
                "(() => { window.runs = (window.runs || 0) + 1; throw new Error('run ' + window.runs); })()",
            ),
            ("expression", "window.runs === undefined;"),
            ("function", "() => true"),
            (
                "body",
                "const later = await Promise.resolve(true); return later",
            ),
            ("compiles", "eval('true')"),
            ("syntax", ")("),
        ] {
            let script = build_wait_script(
                None,
                "css",
                None,
                None,
                None,
                Some(function),
                None,
                150,
                "main",
                &state,
            )
            .await
            .unwrap();
            let events = "window.addEventListener = window.removeEventListener = () => {};";
            for (page, strings) in [("open", true), ("csp", false)] {
                let mut scripts = vec![events.to_string()];
                scripts.extend(test_native_scripts(&script, name, Some("reply")));
                cases.push(
                    json!({"id": format!("{page}-{name}"), "strings": strings, "scripts": scripts}),
                );
            }
        }
        let Some(out) = run_native_harness(&json!(cases)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for page in ["open", "csp"] {
            let result = |name: &str| out[format!("{page}-{name}")]["result"].clone();
            for name in ["promise", "async-function"] {
                assert_eq!(result(name)["timeout"], true, "{page}-{name}: {out}");
            }
            for name in ["expression", "function", "body"] {
                assert_eq!(result(name)["found"], true, "{page}-{name}: {out}");
            }
            assert_eq!(result("throws")["error"], "run 1", "{page}");
        }
        assert_eq!(out["open-compiles"]["result"]["found"], true);
        assert_eq!(out["csp-compiles"]["result"]["code"], "csp_blocks_eval");
        let syntax = wait_outcome(out["open-syntax"]["result"].clone());
        assert_eq!(syntax.execution, ExecutionStatus::NotDispatched);
        assert_eq!(syntax.error.unwrap().code, "invalid_arguments");
        let unparsed = out["csp-syntax"]["error"].as_str().unwrap();
        assert!(unparsed.contains(crate::bridge::PAGE_SCRIPT_SYNTAX));
    }

    #[tokio::test]
    async fn a_wait_ends_only_when_all_its_conditions_hold() {
        // The time of a request starts before node does, so it gets a minute. In
        // the page a minute takes a tenth of a second.
        let page = r#"
            const timer = setTimeout;
            window.setTimeout = (run, ms) => timer(run, ms / 600);
            window.addEventListener = window.removeEventListener = () => {};
            window.__CONNECTOR_SEMANTIC__ = { isConnectorOwned: () => false, isVisible: () => true };
            window.location = { href: 'https://example.test/orders?page=2' };
            window.document = {
                readyState: 'interactive',
                body: { innerText: 'Order\u00a0saved' },
                querySelectorAll: selector => selector === '.toast' ? [{}] : [],
            };"#;
        let all_hold = json!({
            "type": "wait_for",
            "selector": ".toast",
            "state": "visible",
            "text": "Order saved",
            "url": "https://example.test/*",
            "load_state": "domcontentloaded",
            "fn": "location.href.length > 0",
            "timeout": 60_000,
        });
        let cases = [
            ("all", json!({}), true),
            (
                "gone",
                json!({"selector": ".spinner", "state": "detached"}),
                true,
            ),
            ("selector", json!({"selector": ".spinner"}), false),
            ("state", json!({"state": "hidden"}), false),
            ("text", json!({"text": "Order lost"}), false),
            ("url", json!({"url": "https://example.test/"}), false),
            ("load-state", json!({"load_state": "load"}), false),
            ("fn", json!({"fn": "location.href.length < 0"}), false),
        ];
        let mut pages = Vec::new();
        for (name, changed, _) in &cases {
            let mut request = all_hold.clone();
            let fields = request.as_object_mut().unwrap();
            fields.extend(changed.as_object().unwrap().clone());
            let (sent, _) = send(&request, &json!({"found": true})).await;
            let wait = PageScript::trusted(&sent[0]);
            let mut scripts = vec![page.to_string()];
            scripts.extend(test_native_scripts(&wait, name, Some("reply")));
            pages.push(json!({"id": name, "strings": true, "scripts": scripts}));
        }
        let Some(out) = run_native_harness(&json!(pages)) else {
            eprintln!("node unavailable; skipping");
            return;
        };
        for (name, _, found) in cases {
            let result = &out[name]["result"];
            assert_eq!(result["found"], found, "{name}: {out}");
            assert_eq!(result["timeout"] == true, !found, "{name}: {out}");
        }
    }

    #[test]
    fn wait_timeout_preserves_diagnostics_in_a_typed_failure() {
        let data = json!({"found":false,"timeout":true,"elapsed_ms":25,"lastObservation":false});
        let outcome = wait_outcome(data.clone());
        assert_eq!(outcome.error.as_ref().unwrap().code, "condition_timeout");
        assert_eq!(outcome.verification, VerificationStatus::Failed);
        assert!(!outcome.is_success(false));
        let response = Response::with_outcome("wait".into(), outcome);
        assert!(matches!(response.payload, ResponsePayload::Error { .. }));
        assert_eq!(response.outcome.unwrap().data, data);
    }

    #[test]
    fn drag_strategy_accepts_only_known_values() {
        for known in ["auto", "pointer", "html5dnd"] {
            assert_eq!(validate_drag_strategy(known).unwrap(), known);
        }
        let err = validate_drag_strategy("html5").unwrap_err();
        assert!(err.contains("Unknown drag strategy 'html5'"), "{err}");
        assert!(err.contains("auto, pointer, html5dnd"), "{err}");
        assert!(validate_drag_strategy("auto'; alert(1); '").is_err());
    }
}
