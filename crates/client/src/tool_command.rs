//! MCP tool calls: arguments to the plugin's WebSocket command, and the reply
//! to MCP content.
//!
//! The embedded and the standalone server both use [`tool_command`] and
//! [`tool_result`], so a call means the same through either one.

use serde_json::{json, Map, Value};

use crate::error::ConnectorError;
use crate::inspection::{self, lift_images, MCP_IMAGE_MAX_BYTES};
use crate::outcome::{ExecutionOutcome, WorkflowError};

/// Arguments that cannot become a command. Nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolArgumentError {
    code: &'static str,
    message: String,
}

impl ToolArgumentError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_arguments",
            message: message.into(),
        }
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: "unsupported_feature",
            message: message.into(),
        }
    }

    pub fn code(&self) -> &str {
        self.code
    }

    pub fn outcome(&self) -> ExecutionOutcome {
        ExecutionOutcome::not_dispatched(WorkflowError::new(self.code, "preparing", &self.message))
    }
}

impl std::fmt::Display for ToolArgumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolArgumentError {}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Flag,
    Number,
    /// A whole number in this range; `5000.0` is one too.
    Whole(u64, u64),
    TextList,
    Object,
    /// Any JSON, or a value the app checks itself.
    Any,
}

#[derive(Clone, Copy)]
enum Preset {
    None,
    Text(&'static str),
    Flag(bool),
    Whole(u64),
}

impl Preset {
    fn value(self) -> Option<Value> {
        match self {
            Preset::None => None,
            Preset::Text(value) => Some(value.into()),
            Preset::Flag(value) => Some(value.into()),
            Preset::Whole(value) => Some(value.into()),
        }
    }
}

#[derive(Clone, Copy)]
struct Param {
    name: &'static str,
    kind: Kind,
    required: bool,
    preset: Preset,
    /// Accepted besides `name`. Every name also works in snake_case.
    aliases: &'static [&'static str],
}

const fn param(name: &'static str, kind: Kind) -> Param {
    Param {
        name,
        kind,
        required: false,
        preset: Preset::None,
        aliases: &[],
    }
}

const fn text(name: &'static str) -> Param {
    param(name, Kind::Text)
}

const fn flag(name: &'static str) -> Param {
    param(name, Kind::Flag)
}

const fn number(name: &'static str) -> Param {
    param(name, Kind::Number)
}

const fn whole(name: &'static str, min: u64, max: u64) -> Param {
    param(name, Kind::Whole(min, max))
}

const fn list(name: &'static str) -> Param {
    param(name, Kind::TextList)
}

const fn any(name: &'static str) -> Param {
    param(name, Kind::Any)
}

impl Param {
    const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    const fn or(mut self, preset: Preset) -> Self {
        self.preset = preset;
        self
    }

    const fn also(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }

    fn takes(&self, key: &str) -> bool {
        std::iter::once(&self.name)
            .chain(self.aliases)
            .any(|name| *name == key || snake_case(name) == key)
    }

    /// The command field: `fn` is a Rust keyword, so the plugin says `function`.
    fn field(&self) -> String {
        match self.name {
            "fn" => "function".into(),
            name => snake_case(name),
        }
    }

    fn check(&self, value: &Value) -> Result<Value, ToolArgumentError> {
        let name = self.name;
        let expected = match self.kind {
            Kind::Any => return Ok(value.clone()),
            Kind::Text => match value.as_str() {
                Some("") if self.required => {
                    return Err(ToolArgumentError::invalid(format!(
                        "'{name}' must not be empty"
                    )))
                }
                Some(_) => return Ok(value.clone()),
                None => "a string".to_owned(),
            },
            Kind::Flag if value.is_boolean() => return Ok(value.clone()),
            Kind::Flag => "true or false".into(),
            Kind::Number if value.is_number() => return Ok(value.clone()),
            Kind::Number => "a number".into(),
            Kind::Whole(min, max) => {
                match whole_number(value).filter(|n| (min..=max).contains(n)) {
                    Some(n) => return Ok(n.into()),
                    None if max == MAX => format!("a whole number, at least {min}"),
                    None => format!("a whole number from {min} to {max}"),
                }
            }
            Kind::TextList => match value.as_array() {
                Some(items) if items.iter().all(Value::is_string) => return Ok(value.clone()),
                _ => "a list of strings".into(),
            },
            Kind::Object if value.is_object() => return Ok(value.clone()),
            Kind::Object => "an object".into(),
        };
        Err(ToolArgumentError::invalid(format!(
            "'{name}' must be {expected}"
        )))
    }
}

/// Some clients send every number as a float.
fn whole_number(value: &Value) -> Option<u64> {
    const EXACT: f64 = 9_007_199_254_740_992.0;
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0 && (0.0..=EXACT).contains(n))
            .map(|n| n as u64)
    })
}

fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

#[derive(Clone, Copy)]
enum Route {
    /// The WebSocket command of this type; arguments become its fields.
    Command(&'static str),
    /// An operation of the app's `inspection` or `workflow` service, which
    /// checks the values and applies its own defaults.
    Service(&'static str),
    /// Answered by the MCP server itself.
    Server,
}

struct Tool {
    name: &'static str,
    route: Route,
    params: &'static [Param],
}

const fn tool(name: &'static str, route: Route, params: &'static [Param]) -> Tool {
    Tool {
        name,
        route,
        params,
    }
}

const MAX: u64 = u64::MAX;
const MAX_U32: u64 = u32::MAX as u64;
const ON: Preset = Preset::Flag(true);
const OFF: Preset = Preset::Flag(false);

const WINDOW: Param = text("windowId").or(Preset::Text("main"));
/// Without it the tool covers every window.
const ANY_WINDOW: Param = text("windowId");
const TOKEN: Param = any("authToken");
const SINCE: Param = whole("since", 0, MAX);
const SINCE_MARK: Param = text("sinceMark");
const LIMIT: Param = whole("limit", 1, MAX).or(Preset::Whole(100));
const TIMEOUT: Param = whole("timeout", 0, MAX)
    .or(Preset::Whole(5000))
    .also(&["timeoutMs"]);

const INSPECTION: Route = Route::Service("inspection");
const WORKFLOW: Route = Route::Service("workflow");

static TOOLS: &[Tool] = &[
    tool(
        "workflow_run",
        WORKFLOW,
        &[any("spec"), any("waitMs"), TOKEN],
    ),
    tool(
        "workflow_get",
        WORKFLOW,
        &[
            any("runId"),
            any("cursor"),
            any("evidenceId"),
            any("offset"),
            any("include"),
            TOKEN,
        ],
    ),
    tool("workflow_cancel", WORKFLOW, &[any("runId"), TOKEN]),
    tool(
        "workflow_resume",
        WORKFLOW,
        &[
            any("runId"),
            any("expectedRevision"),
            any("checkpointId"),
            any("intent"),
            TOKEN,
        ],
    ),
    tool("workflow_capabilities", WORKFLOW, &[any("windowId")]),
    tool("app_identity", INSPECTION, &[TOKEN]),
    tool(
        "runtime_health",
        INSPECTION,
        &[any("windowId"), any("depth"), any("timeoutMs"), TOKEN],
    ),
    tool(
        "ipc_capture",
        INSPECTION,
        &[
            any("action"),
            any("windowId"),
            any("options"),
            any("captureSessionId"),
            TOKEN,
        ],
    ),
    tool(
        "ipc_query",
        INSPECTION,
        &[
            any("captureSessionId"),
            any("cursor"),
            any("invocationId"),
            any("phase"),
            any("limit"),
            any("maxBytes"),
            TOKEN,
        ],
    ),
    tool(
        "webview_select_element",
        INSPECTION,
        &[
            any("action"),
            any("windowId"),
            any("requestKey"),
            any("timeoutMs"),
            any("timeout"),
            any("waitMs"),
            any("pickerId"),
            any("captureScreenshot"),
            any("screenshotSource"),
            any("includeImage"),
            TOKEN,
        ],
    ),
    tool(
        "webview_execute_js",
        Route::Command("execute_js"),
        &[
            text("script").required(),
            whole("timeoutMs", 1, crate::MAX_EVAL_TIMEOUT_MS),
            flag("readOnly"),
            WINDOW,
        ],
    ),
    tool(
        "resources",
        Route::Command("resources"),
        &[text("action"), text("requestId"), flag("all")],
    ),
    tool("bridge_status", Route::Command("bridge_status"), &[]),
    tool(
        "webview_screenshot",
        Route::Command("screenshot"),
        &[
            text("selector"),
            any("target"),
            any("source"),
            text("format"),
            whole("quality", 1, 100),
            whole("maxWidth", 1, MAX_U32),
            whole("maxBytes", 1, MAX).or(Preset::Whole(MCP_IMAGE_MAX_BYTES)),
            flag("save"),
            text("outputDir"),
            text("nameHint"),
            flag("overwrite"),
            flag("annotate"),
            any("includeImage"),
            any("bringToFront"),
            any("allowWindowPreparation"),
            any("redaction"),
            any("timeoutMs"),
            WINDOW,
            TOKEN,
        ],
    ),
    tool(
        "webview_dom_snapshot",
        Route::Command("dom_snapshot"),
        &[
            text("mode").or(Preset::Text("ai")).also(&["type"]),
            text("selector"),
            whole("maxDepth", 0, MAX),
            whole("maxElements", 0, MAX),
            whole("maxTokens", 0, MAX),
            flag("noSplit"),
            flag("reactEnrich"),
            flag("followPortals"),
            flag("shadowDom"),
            flag("includeRefs").or(OFF),
            whole("timeBudgetMs", 1, 10_000),
            WINDOW,
        ],
    ),
    tool(
        "get_cached_dom",
        Route::Command("get_cached_dom"),
        &[whole("maxChars", 1, MAX), flag("includeHtml"), WINDOW],
    ),
    tool(
        "webview_find_element",
        Route::Command("find_element"),
        &[
            text("selector").required(),
            text("strategy").or(Preset::Text("css")),
            text("target"),
            whole("limit", 1, MAX),
            WINDOW,
        ],
    ),
    tool(
        "webview_get_styles",
        Route::Command("get_styles"),
        &[text("selector").required(), list("properties"), WINDOW],
    ),
    tool(
        "webview_interact",
        Route::Command("interact"),
        &[
            text("action").required(),
            text("selector"),
            text("strategy").or(Preset::Text("css")),
            number("x"),
            number("y"),
            text("direction"),
            number("distance"),
            text("value"),
            text("targetSelector"),
            number("targetX"),
            number("targetY"),
            whole("steps", 1, MAX_U32),
            whole("durationMs", 0, MAX_U32),
            text("dragStrategy"),
            WINDOW,
        ],
    ),
    tool(
        "webview_keyboard",
        Route::Command("keyboard"),
        &[
            text("action").required(),
            text("selector"),
            text("text"),
            text("key"),
            list("modifiers"),
            WINDOW,
        ],
    ),
    tool(
        "webview_wait_for",
        Route::Command("wait_for"),
        &[
            text("selector"),
            text("strategy").or(Preset::Text("css")),
            text("text"),
            text("url"),
            text("loadState"),
            text("fn").also(&["function", "condition"]),
            text("state"),
            TIMEOUT,
            WINDOW,
        ],
    ),
    tool(
        "webview_locator",
        Route::Command("locator"),
        &[
            text("role"),
            text("text"),
            text("label"),
            text("placeholder"),
            text("alt"),
            text("title"),
            text("testId").also(&["testid"]),
            text("name"),
            flag("exact"),
            flag("first"),
            flag("last"),
            whole("nth", 0, MAX),
            text("action"),
            text("value"),
            WINDOW,
        ],
    ),
    tool(
        "webview_get_pointed_element",
        Route::Command("get_pointed_element"),
        &[WINDOW],
    ),
    // `action` picks the command.
    tool(
        "manage_window",
        Route::Command("window_list"),
        &[
            text("action").required(),
            whole("width", 1, MAX_U32),
            whole("height", 1, MAX_U32),
            WINDOW,
        ],
    ),
    tool(
        "ipc_get_backend_state",
        Route::Command("backend_state"),
        &[],
    ),
    tool(
        "ipc_execute_command",
        Route::Command("ipc_execute_command"),
        &[
            text("command").required(),
            param("args", Kind::Object),
            whole("timeoutMs", 1, 600_000),
            WINDOW,
        ],
    ),
    tool(
        "ipc_monitor",
        Route::Command("ipc_monitor"),
        &[text("action").required(), WINDOW],
    ),
    tool(
        "ipc_get_captured",
        Route::Command("ipc_get_captured"),
        &[text("filter"), text("pattern"), SINCE, SINCE_MARK, LIMIT],
    ),
    tool(
        "ipc_emit_event",
        Route::Command("ipc_emit_event"),
        &[text("eventName").required(), any("payload")],
    ),
    tool(
        "ipc_listen",
        Route::Command("ipc_listen"),
        &[text("action").required(), list("events"), ANY_WINDOW],
    ),
    tool(
        "event_get_captured",
        Route::Command("event_get_captured"),
        &[text("event"), text("pattern"), SINCE, SINCE_MARK, LIMIT],
    ),
    tool(
        "read_logs",
        Route::Command("console_logs"),
        &[
            whole("lines", 1, MAX).or(Preset::Whole(50)),
            text("filter"),
            text("pattern"),
            text("level"),
            SINCE_MARK,
            WINDOW,
        ],
    ),
    tool(
        "read_log_file",
        Route::Command("read_log_file"),
        &[
            text("source").required(),
            whole("lines", 1, MAX).or(Preset::Whole(100)),
            text("level"),
            text("pattern"),
            SINCE,
            SINCE_MARK,
            flag("previous"),
            ANY_WINDOW,
        ],
    ),
    tool(
        "clear_logs",
        Route::Command("clear_logs"),
        &[text("source").or(Preset::Text("all"))],
    ),
    tool(
        "runtime_get_captured",
        Route::Command("runtime_get_captured"),
        &[
            text("kind"),
            text("level"),
            text("pattern"),
            SINCE,
            SINCE_MARK,
            LIMIT,
            ANY_WINDOW,
        ],
    ),
    tool("runtime_clear", Route::Command("clear_logs"), &[]),
    tool(
        "artifact_list",
        Route::Command("artifact_list"),
        &[text("kind"), LIMIT, TOKEN],
    ),
    tool(
        "artifact_read",
        Route::Command("artifact_read"),
        &[
            text("artifact").required().also(&["artifactId"]),
            flag("includeImage"),
            TOKEN,
        ],
    ),
    tool(
        "artifact_compare",
        Route::Command("artifact_compare"),
        &[
            text("before").required().also(&["baselineId"]),
            text("after").required().also(&["currentId"]),
            number("threshold"),
            TOKEN,
        ],
    ),
    tool(
        "artifact_prune",
        Route::Command("artifact_prune"),
        &[
            whole("keep", 0, MAX).or(Preset::Whole(50)),
            text("kind"),
            flag("deleteFiles").or(ON),
            TOKEN,
        ],
    ),
    tool("debug_mark", Route::Command("debug_mark"), &[text("label")]),
    tool(
        "debug_snapshot",
        Route::Command("debug_snapshot"),
        &[
            flag("includeDom").or(ON),
            flag("includeScreenshot").or(OFF),
            flag("includeLogs").or(ON),
            flag("includeIpc").or(OFF),
            flag("includeEvents").or(OFF),
            flag("includeRuntime").or(ON),
            SINCE,
            SINCE_MARK,
            whole("maxTokens", 0, MAX),
            text("screenshotNameHint"),
            WINDOW,
        ],
    ),
    tool(
        "webview_act_and_verify",
        Route::Command("webview_act_and_verify"),
        &[
            text("action").required(),
            text("selector"),
            text("text"),
            text("key"),
            text("targetSelector"),
            text("waitForSelector"),
            text("waitForText"),
            TIMEOUT,
            flag("verifyDom").or(OFF),
            flag("verifyScreenshot").or(OFF),
            flag("includeLogs").or(ON),
            flag("includeIpc").or(OFF),
            flag("includeRuntime").or(ON),
            WINDOW,
        ],
    ),
    tool(
        "webview_search_snapshot",
        Route::Command("search_snapshot"),
        &[
            text("pattern").required(),
            whole("context", 0, 10).or(Preset::Whole(2)),
            text("mode").or(Preset::Text("ai")),
            flag("fresh"),
            WINDOW,
        ],
    ),
    tool(
        "batch_actions",
        Route::Server,
        &[
            any("actions").required(),
            text("mode"),
            flag("stopOnError"),
            whole("maxParallel", 1, MAX),
            whole("timeoutMs", 1, MAX),
            text("save"),
        ],
    ),
    tool("get_setup_instructions", Route::Server, &[]),
    tool("list_devices", Route::Server, &[]),
    tool(
        "driver_session",
        Route::Server,
        &[
            text("action").required(),
            text("host"),
            whole("port", 1, 65_535),
            text("appInstanceId"),
        ],
    ),
];

fn find(name: &str) -> Result<&'static Tool, ToolArgumentError> {
    TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| ToolArgumentError::unsupported(format!("Unknown tool: {name}")))
}

/// Whether `tool` takes this argument, in camelCase or snake_case.
pub fn accepts(tool: &str, argument: &str) -> bool {
    find(tool).is_ok_and(|tool| tool.params.iter().any(|param| param.takes(argument)))
}

/// The documented names of a tool's arguments; `None` for an unknown tool.
pub fn argument_names(tool: &str) -> Option<Vec<&'static str>> {
    find(tool)
        .ok()
        .map(|tool| tool.params.iter().map(|param| param.name).collect())
}

/// Checked arguments under their documented names, without defaults.
/// `null` counts as absent.
pub fn tool_arguments(tool: &str, args: &Value) -> Result<Value, ToolArgumentError> {
    let tool = find(tool)?;
    let mut checked = Map::new();
    let mut unknown = Vec::new();
    let given = match args {
        Value::Null => None,
        Value::Object(given) => Some(given),
        _ => return Err(ToolArgumentError::invalid("arguments must be an object")),
    };
    for (key, value) in given.into_iter().flatten() {
        let Some(param) = tool.params.iter().find(|param| param.takes(key)) else {
            unknown.push(format!("'{key}'"));
            continue;
        };
        if value.is_null() {
            continue;
        }
        let value = param.check(value)?;
        if checked.get(param.name).is_some_and(|other| other != &value) {
            return Err(ToolArgumentError::invalid(format!(
                "'{}' is given twice with different values",
                param.name
            )));
        }
        checked.insert(param.name.into(), value);
    }
    if !unknown.is_empty() {
        let names: Vec<_> = tool.params.iter().map(|param| param.name).collect();
        let valid = if names.is_empty() {
            "it takes none".into()
        } else {
            format!("valid arguments: {}", names.join(", "))
        };
        return Err(ToolArgumentError::invalid(format!(
            "unknown argument {} for {}; {valid}",
            unknown.join(", "),
            tool.name
        )));
    }
    if let Some(param) = tool
        .params
        .iter()
        .find(|param| param.required && !checked.contains_key(param.name))
    {
        return Err(ToolArgumentError::invalid(format!(
            "{} needs '{}'",
            tool.name, param.name
        )));
    }
    Ok(Value::Object(checked))
}

/// Turn an MCP tool call into the plugin's WebSocket command, without an `id`.
pub fn tool_command(tool: &str, args: &Value) -> Result<Value, ToolArgumentError> {
    let spec = find(tool)?;
    let mut args = tool_arguments(tool, args)?;
    let mut kind = match spec.route {
        Route::Command(kind) => kind,
        Route::Service(service) => return Ok(operation(service, tool, args)),
        Route::Server => {
            return Err(ToolArgumentError::unsupported(format!(
                "{tool} is answered by the MCP server, not by the app"
            )))
        }
    };
    if inspection::protected_artifact_request(tool, &args) {
        let args = inspection::protected_artifact_args(&args).map_err(|error| {
            ToolArgumentError::invalid(error["message"].as_str().unwrap_or("invalid artifact id"))
        })?;
        return Ok(operation("inspection", tool, args));
    }
    match tool {
        "webview_screenshot" if inspection::is_rich_screenshot(&args) => {
            if args.get("maxBytes").is_none() {
                args["maxBytes"] = json!(MCP_IMAGE_MAX_BYTES);
            }
            return Ok(operation("inspection", tool, args));
        }
        "webview_execute_js" if args["script"].as_str().is_some_and(|s| s.trim().is_empty()) => {
            return Err(ToolArgumentError::invalid(
                "'script' is empty; pass the JavaScript to evaluate",
            ));
        }
        "manage_window" => kind = window_command(&args)?,
        _ => {}
    }
    let mut command = Map::new();
    command.insert("type".into(), kind.into());
    for param in spec.params {
        if !command_takes(kind, param.name) {
            continue;
        }
        let given = args.get(param.name).cloned();
        if let Some(value) = given.or_else(|| param.preset.value()) {
            command.insert(param.field(), value);
        }
    }
    if tool == "runtime_clear" {
        command.insert("source".into(), "runtime".into());
    }
    Ok(Value::Object(command))
}

fn operation(service: &str, tool: &str, args: Value) -> Value {
    json!({ "type": service, "operation": tool, "args": args })
}

fn window_command(args: &Value) -> Result<&'static str, ToolArgumentError> {
    match args["action"].as_str() {
        Some("list") => Ok("window_list"),
        Some("info") => Ok("window_info"),
        Some("focus") => Ok("window_focus"),
        Some("resize") if args.get("width").is_none() || args.get("height").is_none() => Err(
            ToolArgumentError::invalid("manage_window resize needs 'width' and 'height'"),
        ),
        Some("resize") => Ok("window_resize"),
        _ => Err(ToolArgumentError::invalid(
            "'action' must be list, info, resize or focus",
        )),
    }
}

/// Leaves out arguments that steer the mapping or the reply, not the app.
fn command_takes(kind: &str, argument: &str) -> bool {
    match kind {
        "window_list" => false,
        "window_info" | "window_focus" => argument == "windowId",
        "window_resize" => argument != "action",
        "artifact_read" => argument == "artifact",
        _ => true,
    }
}

/// Client wait for `command`: long enough for the app's own deadline to end
/// it, so the answer is the app's and not a transport timeout.
pub fn client_timeout_ms(command: &Value) -> u64 {
    let given = |field: &str| command.get(field).and_then(Value::as_u64);
    let operation = match command["type"].as_str().unwrap_or_default() {
        "execute_js" => given("timeout_ms").unwrap_or(crate::DEFAULT_EVAL_TIMEOUT_MS),
        "wait_for" => given("timeout").unwrap_or(5_000),
        // The page's walk, and what the plugin allows for everything around it.
        "dom_snapshot" => given("time_budget_ms").unwrap_or(1_000).min(10_000) + 14_000,
        "webview_act_and_verify" => given("timeout").unwrap_or(5_000).saturating_add(40_000),
        "ipc_execute_command" => given("timeout_ms").unwrap_or(15_000),
        "interact" => given("duration_ms").unwrap_or(0).saturating_add(15_000),
        "screenshot" | "debug_snapshot" => 40_000,
        "workflow" => {
            let wait = command["args"]["waitMs"].as_u64().unwrap_or(0);
            wait.min(30_000) + 15_000
        }
        _ => 15_000,
    };
    crate::command_timeout_ms(operation)
}

/// 0 = completed, 1 = known failure, 2 = running, paused or unknown. Reads
/// only the workflow report's own fields, never business data in it.
pub fn workflow_exit_code(report: &Value) -> i32 {
    match report.get("status").and_then(Value::as_str) {
        Some("completed") => {
            let verdicts = ["goalStatus", "originalTestVerdict"]
                .map(|field| report.get(field).and_then(Value::as_str));
            if verdicts.contains(&Some("failed")) {
                1
            } else if verdicts.contains(&Some("inconclusive")) {
                2
            } else {
                0
            }
        }
        Some("failed" | "cancelled" | "expired" | "rejected") => 1,
        _ => 2,
    }
}

/// Shape a finished call as an MCP `tools/call` result: the reply as one
/// compact text block and as `structuredContent`, images as image blocks.
pub fn tool_result(
    tool: &str,
    args: &Value,
    reply: Result<Value, String>,
    outcome: Option<&ExecutionOutcome>,
) -> Value {
    let mut result = match reply {
        Ok(data) => {
            let mut result = success(tool, args, data);
            if let Some(outcome) = outcome {
                let mut outcome = json!(outcome);
                // The text block already carries the data.
                outcome.as_object_mut().map(|fields| fields.remove("data"));
                result["outcome"] = outcome;
            }
            result
        }
        Err(error) => failure(&error, outcome),
    };
    // Where there is `structuredContent`, Codex gives its model nothing else,
    // so it would not see the image.
    let mut blocks = result["content"].as_array().into_iter().flatten();
    if blocks.any(|block| block["type"] == "image") {
        result
            .as_object_mut()
            .map(|fields| fields.remove("structuredContent"));
    }
    result
}

fn success(tool: &str, args: &Value, mut data: Value) -> Value {
    let include_image = ["includeImage", "include_image"]
        .iter()
        .find_map(|name| args.get(name)?.as_bool());
    if tool == "webview_select_element" {
        return inspection::picker_mcp_content(data, include_image.unwrap_or(false));
    }
    let mut images = lift_images(&mut data);
    let failed = match tool {
        "batch_actions" => {
            for log in data["logs"].as_array_mut().into_iter().flatten() {
                let tool = log["tool"].as_str().unwrap_or_default().to_owned();
                if let Some(result) = log.get_mut("result") {
                    images.extend(lift_images(result));
                    drop_ref_tables(&tool, result);
                    // The outcome repeats what `result` already carries.
                    if let Some(outcome) = log["outcome"].as_object_mut() {
                        outcome.remove("data");
                    }
                } else if let Some(data) = log.pointer_mut("/outcome/data") {
                    images.extend(lift_images(data));
                }
            }
            data["ok"] == false
        }
        "workflow_run" | "workflow_get" | "workflow_cancel" | "workflow_resume" => {
            workflow_exit_code(&data) == 1
        }
        "webview_dom_snapshot" => {
            let asked = ["includeRefs", "include_refs"].map(|name| args.get(name));
            // Plugins up to 0.17.12 always send them.
            if !asked.contains(&Some(&Value::Bool(true))) {
                for table in ["refs", "allRefs", "semanticCoverage"] {
                    data.as_object_mut().map(|fields| fields.remove(table));
                }
            }
            false
        }
        // Each part fails on its own, and nobody looks for an error inside the
        // report of a call that worked.
        "debug_snapshot" => {
            let mut parts = data.as_object().into_iter().flatten();
            parts.any(|(_, part)| part["error"].is_string())
        }
        _ => {
            drop_ref_tables(tool, &mut data);
            false
        }
    };
    if include_image == Some(false) {
        images.clear();
    }
    content(data, images, failed)
}

/// `@eN` is all an agent needs: the app looks it up in its own table. The table
/// in these replies is for the command line, and grows with the page.
fn drop_ref_tables(tool: &str, data: &mut Value) {
    if matches!(tool, "webview_find_element" | "get_cached_dom") {
        data.as_object_mut().map(|fields| fields.remove("refs"));
    }
}

fn failure(error: &str, outcome: Option<&ExecutionOutcome>) -> Value {
    // Inspection and workflow errors are JSON reports: keep their fields, so
    // the code is readable without decoding a string.
    let mut report = match serde_json::from_str(error) {
        Ok(Value::Object(report)) => report,
        _ => Map::from_iter([("error".to_owned(), error.into())]),
    };
    if !report.contains_key("outcome") {
        // Inspection and workflow errors come without one; their code tells
        // whether anything ran.
        let outcome = outcome
            .cloned()
            .or_else(|| ConnectorError::parse(error).outcome().cloned());
        if let Some(outcome) = outcome {
            report.insert("outcome".into(), json!(outcome));
        }
    }
    let mut images = Vec::new();
    if let Some(outcome) = report.get_mut("outcome").and_then(Value::as_object_mut) {
        if outcome.get("data").is_some_and(Value::is_null) {
            outcome.remove("data");
        } else if let Some(data) = outcome.get_mut("data") {
            images = lift_images(data);
        }
    }
    content(Value::Object(report), images, true)
}

fn content(data: Value, images: Vec<Value>, failed: bool) -> Value {
    let text = match &data {
        Value::String(text) => text.clone(),
        data => data.to_string(),
    };
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    blocks.extend(images);
    let mut result = json!({ "content": blocks });
    if data.is_object() {
        result["structuredContent"] = data;
    }
    if failed {
        result["isError"] = json!(true);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::EffectStatus;

    fn command(tool: &str, args: Value) -> Value {
        tool_command(tool, &args).unwrap_or_else(|error| panic!("{tool} {args}: {error}"))
    }

    fn rejected(tool: &str, args: Value) -> String {
        let error = tool_command(tool, &args).expect_err(tool);
        assert_eq!(error.code(), "invalid_arguments", "{tool} {args}");
        error.to_string()
    }

    #[test]
    fn no_argument_name_is_ambiguous() {
        let mut names: Vec<_> = TOOLS.iter().map(|tool| tool.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TOOLS.len(), "a tool is listed twice");
        for tool in TOOLS {
            for param in tool.params {
                for name in std::iter::once(&param.name).chain(param.aliases) {
                    for spelling in [(*name).to_owned(), snake_case(name)] {
                        let takers = tool.params.iter().filter(|p| p.takes(&spelling)).count();
                        assert_eq!(takers, 1, "{} {spelling}", tool.name);
                    }
                }
            }
        }
    }

    #[test]
    fn camel_and_snake_case_mean_the_same() {
        for (tool, camel, snake) in [
            (
                "webview_interact",
                json!({"action":"drag","targetSelector":"#b","durationMs":50,"windowId":"side"}),
                json!({"action":"drag","target_selector":"#b","duration_ms":50,"window_id":"side"}),
            ),
            (
                "webview_wait_for",
                json!({"fn":"window.ready","timeout":9}),
                json!({"condition":"window.ready","timeout_ms":9}),
            ),
            (
                "webview_locator",
                json!({"testId":"save"}),
                json!({"testid":"save"}),
            ),
            (
                "webview_dom_snapshot",
                json!({"mode":"structure"}),
                json!({"type":"structure"}),
            ),
            (
                "artifact_compare",
                json!({"before":"a.png","after":"b.png"}),
                json!({"baselineId":"a.png","current_id":"b.png"}),
            ),
            (
                "runtime_health",
                json!({"windowId":"side","timeoutMs":300}),
                json!({"window_id":"side","timeout_ms":300}),
            ),
        ] {
            assert_eq!(command(tool, camel), command(tool, snake), "{tool}");
        }
        assert_eq!(
            command("read_logs", json!({"windowId":"side"}))["window_id"],
            "side"
        );
        assert!(accepts("read_logs", "windowId") && accepts("read_logs", "window_id"));
        assert!(!accepts("bridge_status", "windowId"));
        assert!(!accepts("no_such_tool", "windowId"));
    }

    #[test]
    fn unknown_and_contradicting_arguments_are_errors() {
        let error = rejected(
            "get_cached_dom",
            json!({"window":"side","maxChars":10,"html":true}),
        );
        assert_eq!(
            error,
            "unknown argument 'html', 'window' for get_cached_dom; \
             valid arguments: maxChars, includeHtml, windowId"
        );
        assert_eq!(
            rejected("bridge_status", json!({"windowId":"main"})),
            "unknown argument 'windowId' for bridge_status; it takes none"
        );
        // The app's own services get the same check.
        assert!(rejected("ipc_query", json!({"sessionId":"s"})).contains("captureSessionId"));
        assert_eq!(
            rejected("read_logs", json!({"windowId":"main","window_id":"side"})),
            "'windowId' is given twice with different values"
        );
        command("read_logs", json!({"windowId":"side","window_id":"side"}));
        assert_eq!(
            rejected("read_logs", json!([])),
            "arguments must be an object"
        );
        let error = tool_command("no_such_tool", &json!({})).unwrap_err();
        assert_eq!(error.code(), "unsupported_feature");
        assert_eq!(error.outcome().effect, EffectStatus::None);
    }

    #[test]
    fn wrong_types_and_ranges_are_errors() {
        for (tool, args, message) in [
            (
                "webview_dom_snapshot",
                json!({"maxTokens":"4000"}),
                "'maxTokens' must be a whole number, at least 0",
            ),
            (
                "webview_dom_snapshot",
                json!({"timeBudgetMs":60000}),
                "'timeBudgetMs' must be a whole number from 1 to 10000",
            ),
            (
                "webview_screenshot",
                json!({"maxWidth":1.5}),
                "'maxWidth' must be a whole number from 1 to 4294967295",
            ),
            (
                "webview_interact",
                json!({"action":"click","x":"10"}),
                "'x' must be a number",
            ),
            (
                "webview_locator",
                json!({"exact":"yes"}),
                "'exact' must be true or false",
            ),
            (
                "ipc_listen",
                json!({"action":"start","events":"saved"}),
                "'events' must be a list of strings",
            ),
            (
                "ipc_execute_command",
                json!({"command":"save","args":"{}"}),
                "'args' must be an object",
            ),
            (
                "webview_interact",
                json!({}),
                "webview_interact needs 'action'",
            ),
            (
                "webview_find_element",
                json!({"selector":""}),
                "'selector' must not be empty",
            ),
            (
                "webview_execute_js",
                json!({"script":" \n"}),
                "'script' is empty; pass the JavaScript to evaluate",
            ),
            (
                "manage_window",
                json!({"action":"resize","width":800}),
                "manage_window resize needs 'width' and 'height'",
            ),
            (
                "manage_window",
                json!({"action":"close"}),
                "'action' must be list, info, resize or focus",
            ),
        ] {
            assert_eq!(rejected(tool, args), message);
        }
        let timeout = command("webview_wait_for", json!({"text":"x","timeout":2000.0}));
        assert_eq!(timeout["timeout"].as_u64(), Some(2000));
    }

    #[test]
    fn documented_defaults_are_sent() {
        for (tool, args, expected) in [
            (
                "debug_snapshot",
                json!({}),
                json!({"type":"debug_snapshot","window_id":"main","include_dom":true,
                    "include_screenshot":false,"include_logs":true,"include_ipc":false,
                    "include_events":false,"include_runtime":true}),
            ),
            (
                "webview_act_and_verify",
                json!({"action":"click","selector":"@e1","includeLogs":false}),
                json!({"type":"webview_act_and_verify","action":"click","selector":"@e1",
                    "window_id":"main","timeout":5000,"verify_dom":false,
                    "verify_screenshot":false,"include_logs":false,"include_ipc":false,
                    "include_runtime":true}),
            ),
            (
                "webview_dom_snapshot",
                json!({"noSplit":true,"selector":null}),
                json!({"type":"dom_snapshot","mode":"ai","no_split":true,"include_refs":false,
                    "window_id":"main"}),
            ),
            (
                "webview_screenshot",
                json!({}),
                json!({"type":"screenshot","max_bytes":3145728,"window_id":"main"}),
            ),
            // Absent means every window here, not `main`.
            (
                "ipc_listen",
                json!({"action":"start","events":["saved"]}),
                json!({"type":"ipc_listen","action":"start","events":["saved"]}),
            ),
            (
                "runtime_clear",
                json!({}),
                json!({"type":"clear_logs","source":"runtime"}),
            ),
        ] {
            assert_eq!(command(tool, args), expected, "{tool}");
        }
    }

    #[test]
    fn one_tool_can_reach_different_commands() {
        assert_eq!(
            command("manage_window", json!({"action":"list","windowId":"side"})),
            json!({"type":"window_list"})
        );
        assert_eq!(
            command("manage_window", json!({"action":"focus","windowId":"side"})),
            json!({"type":"window_focus","window_id":"side"})
        );
        assert_eq!(
            command(
                "manage_window",
                json!({"action":"resize","width":800,"height":600})
            ),
            json!({"type":"window_resize","window_id":"main","width":800,"height":600})
        );
        // A source, mask or token needs the inspection pipeline.
        assert_eq!(
            command("webview_screenshot", json!({"source":"auto","max_width":9})),
            json!({"type":"inspection","operation":"webview_screenshot",
                "args":{"source":"auto","maxWidth":9,"maxBytes":3145728}})
        );
        assert_eq!(
            command(
                "webview_screenshot",
                json!({"include_image":false,"max_bytes":5})
            )["args"],
            json!({"includeImage":false,"maxBytes":5})
        );
        assert_eq!(
            command(
                "artifact_read",
                json!({"artifactId":"shot_1","includeImage":false})
            ),
            json!({"type":"artifact_read","artifact":"shot_1"})
        );
        assert_eq!(
            command(
                "artifact_read",
                json!({"artifact":"artifact-1","includeImage":false})
            ),
            json!({"type":"inspection","operation":"artifact_read",
                "args":{"artifactId":"artifact-1","includeImage":false}})
        );
        assert_eq!(
            command("workflow_get", json!({"run_id":"r","authToken":"t"})),
            json!({"type":"workflow","operation":"workflow_get",
                "args":{"runId":"r","authToken":"t"}})
        );
        for tool in [
            "batch_actions",
            "driver_session",
            "list_devices",
            "get_setup_instructions",
        ] {
            let args = json!({"actions":[],"action":"start"});
            let args = Value::Object(
                args.as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| accepts(tool, key))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            );
            let error = tool_command(tool, &args).unwrap_err();
            assert_eq!(error.code(), "unsupported_feature", "{tool}");
        }
        assert_eq!(
            tool_arguments(
                "driver_session",
                &json!({"action":"start","app_instance_id":"i"})
            ),
            Ok(json!({"action":"start","appInstanceId":"i"}))
        );
    }

    #[test]
    fn the_client_outwaits_the_queue_and_the_operation() {
        for (command, operation) in [
            (json!({"type":"execute_js"}), 30_000),
            (json!({"type":"execute_js","timeout_ms":600_000}), 600_000),
            (json!({"type":"wait_for","timeout":90_000}), 90_000),
            (
                json!({"type":"webview_act_and_verify","timeout":9_000}),
                49_000,
            ),
            (
                json!({"type":"ipc_execute_command","timeout_ms":120_000}),
                120_000,
            ),
            (json!({"type":"backend_state"}), 15_000),
            (json!({"type":"dom_snapshot"}), 15_000),
            (
                json!({"type":"dom_snapshot","time_budget_ms":10_000}),
                24_000,
            ),
            (
                json!({"type":"workflow","operation":"workflow_run","args":{"waitMs":30_000}}),
                45_000,
            ),
        ] {
            assert_eq!(
                client_timeout_ms(&command),
                crate::command_timeout_ms(operation),
                "{command}"
            );
            assert!(client_timeout_ms(&command) > crate::LEASE_QUEUE_WAIT_MS + operation);
        }
        assert_eq!(
            client_timeout_ms(&json!({"type":"wait_for","timeout":u64::MAX})),
            u64::MAX
        );
    }

    #[test]
    fn workflow_exit_codes_keep_pending_and_unknown_distinct_from_success() {
        for (report, code) in [
            (json!({"status":"completed","goalStatus":"passed"}), 0),
            (
                json!({"status":"completed","goalStatus":"not_requested","data":{"error":"business data"}}),
                0,
            ),
            (
                json!({"status":"completed","goalStatus":"passed","originalTestVerdict":"failed","recoveryOccurred":true}),
                1,
            ),
            (json!({"status":"completed","goalStatus":"failed"}), 1),
            (json!({"status":"completed","goalStatus":"inconclusive"}), 2),
            (json!({"status":"failed"}), 1),
            (json!({"status":"cancelled"}), 1),
            (json!({"status":"expired"}), 1),
            (json!({"status":"created"}), 2),
            (json!({"status":"running"}), 2),
            (json!({"status":"paused"}), 2),
            (json!({"status":"cancel_requested"}), 2),
            (json!({"status":"interrupted"}), 2),
            (json!({"status":"outcome_unknown"}), 2),
        ] {
            assert_eq!(workflow_exit_code(&report), code, "{report}");
        }
    }

    #[test]
    fn a_reply_is_sent_once_with_its_outcome_beside_it() {
        let data = json!({"windows":[{"label":"main"}]});
        let outcome = ExecutionOutcome::completed(data.clone(), EffectStatus::None);
        let result = tool_result(
            "manage_window",
            &json!({}),
            Ok(data.clone()),
            Some(&outcome),
        );
        assert_eq!(result["structuredContent"], data);
        assert_eq!(
            result["content"][0]["text"],
            r#"{"windows":[{"label":"main"}]}"#
        );
        assert_eq!(result["outcome"]["execution"], "completed");
        assert!(result["outcome"].get("data").is_none());
        assert!(result.get("isError").is_none());

        let text = tool_result("webview_execute_js", &json!({}), Ok(json!("a\nb")), None);
        assert_eq!(text, json!({"content":[{"type":"text","text":"a\nb"}]}));
        // An app's own `error` field is data.
        let data = tool_result(
            "webview_execute_js",
            &json!({}),
            Ok(json!({"error":"mine"})),
            None,
        );
        assert!(data.get("isError").is_none());
        for (tool, data) in [
            ("batch_actions", json!({"ok":false,"logs":[]})),
            ("workflow_get", json!({"status":"failed"})),
            (
                "debug_snapshot",
                json!({"dom":{"error":"window_not_ready"},"logs":{"count":0}}),
            ),
        ] {
            assert_eq!(
                tool_result(tool, &json!({}), Ok(data), None)["isError"],
                true
            );
        }
    }

    /// Codex gives its model `structuredContent` alone where there is any, so
    /// a result with an image has none.
    #[test]
    fn images_leave_the_json_whatever_the_tool() {
        let image = |data: &str| json!({"type":"image","data":data,"mimeType":"image/png"});
        let report = |result: &Value| -> Value {
            assert!(result.get("structuredContent").is_none(), "{result}");
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let result = tool_result(
            "debug_snapshot",
            &json!({}),
            Ok(json!({"screenshot":{"base64":"QUJD","mimeType":"image/png","path":"a.png"}})),
            None,
        );
        assert!(result.get("isError").is_none());
        assert_eq!(result["content"][1], image("QUJD"));
        assert_eq!(
            report(&result),
            json!({"screenshot":{"mimeType":"image/png","path":"a.png"}})
        );

        let shot = json!({"base64":"QUJD","mimeType":"image/png"});
        let hidden = tool_result(
            "artifact_read",
            &json!({"include_image":false}),
            Ok(shot.clone()),
            None,
        );
        assert_eq!(hidden["content"].as_array().unwrap().len(), 1);
        assert_eq!(hidden["structuredContent"], json!({"mimeType":"image/png"}));

        let picked = json!({"status":"selected","screenshot":{"status":"captured",
            "redaction":{"status":"applied"},"image":shot}});
        for include in [true, false] {
            let args = json!({"action":"get","pickerId":"p","includeImage":include});
            let picked = tool_result("webview_select_element", &args, Ok(picked.clone()), None);
            assert!(!picked["content"][0].to_string().contains("QUJD"));
            if include {
                assert_eq!(picked["content"][1], image("QUJD"));
                assert_eq!(report(&picked)["status"], "selected");
            } else {
                assert_eq!(picked["structuredContent"]["status"], "selected");
            }
        }

        let batch = tool_result(
            "batch_actions",
            &json!({}),
            Ok(json!({"ok":false,"logs":[
                {"result":shot,"outcome":{"execution":"completed","data":shot}},
                {"error":"failed","outcome":{"execution":"failed","data":shot}},
            ]})),
            None,
        );
        assert_eq!(
            batch["content"].as_array().unwrap()[1..],
            [image("QUJD"), image("QUJD")]
        );
        assert_eq!(
            report(&batch)["logs"],
            json!([
                {"result":{"mimeType":"image/png"},"outcome":{"execution":"completed"}},
                {"error":"failed","outcome":{"execution":"failed","data":{"mimeType":"image/png"}}},
            ])
        );

        // A failed verdict carries its evidence in the outcome.
        let mut outcome = ExecutionOutcome::failed(
            WorkflowError::new("postcondition_failed", "verifying", "text never appeared"),
            EffectStatus::Possible,
        );
        outcome.data = json!({"verdict":"failed","screenshot":shot});
        let failed = tool_result(
            "webview_act_and_verify",
            &json!({}),
            Err("text never appeared".into()),
            Some(&outcome),
        );
        assert_eq!(failed["isError"], true);
        assert_eq!(failed["content"][1], image("QUJD"));
        let failed = report(&failed);
        assert_eq!(failed["error"], "text never appeared");
        assert_eq!(
            failed["outcome"]["data"],
            json!({"verdict":"failed","screenshot":{"mimeType":"image/png"}})
        );
    }

    #[test]
    fn error_codes_are_readable_without_decoding_a_string() {
        let outcome = ExecutionOutcome::not_dispatched(WorkflowError::new(
            "unauthorized",
            "preparing",
            "token does not match",
        ));
        let report = json!({"code":"unauthorized","message":"token does not match"});
        let result = tool_result(
            "ipc_query",
            &json!({}),
            Err(report.to_string()),
            Some(&outcome),
        );
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["code"], "unauthorized");
        assert_eq!(
            result["structuredContent"]["outcome"]["execution"],
            "not_dispatched"
        );
        // The envelope a WebSocket client returns is not wrapped again.
        let envelope =
            json!({"error":"disabled","outcome":{"execution":"not_dispatched","data":null}});
        let result = tool_result(
            "webview_interact",
            &json!({}),
            Err(envelope.to_string()),
            Some(&outcome),
        );
        assert_eq!(
            result["structuredContent"],
            json!({"error":"disabled","outcome":{"execution":"not_dispatched"}})
        );
        // Without an outcome, the code says whether anything ran.
        for (error, code, execution) in [
            (
                "Not connected".to_owned(),
                "not_connected",
                "not_dispatched",
            ),
            (report.to_string(), "unauthorized", "not_dispatched"),
        ] {
            let result = tool_result("ipc_query", &json!({}), Err(error), None);
            let outcome = &result["structuredContent"]["outcome"];
            assert_eq!(outcome["error"]["code"], code);
            assert_eq!(outcome["execution"], execution);
        }
        let silent = tool_result("ipc_query", &json!({}), Err("broken".into()), None);
        assert_eq!(silent["structuredContent"], json!({"error":"broken"}));
    }

    #[test]
    fn ref_tables_stay_with_the_app() {
        let refs = json!({"e1":{"selector":"#a"}});
        let found = json!({"count":1,"elements":[{"ref":"e1"}],"refs":refs});
        let result = tool_result("webview_find_element", &json!({}), Ok(found.clone()), None);
        assert_eq!(
            result["structuredContent"],
            json!({"count":1,"elements":[{"ref":"e1"}]})
        );
        let batch = tool_result(
            "batch_actions",
            &json!({}),
            Ok(json!({"ok":true,"logs":[{"tool":"webview_find_element","result":found}]})),
            None,
        );
        assert!(!batch.to_string().contains("#a"));

        let snapshot = json!({"snapshot":"- button [ref=e1]","refs":refs,"semanticCoverage":{}});
        let result = tool_result(
            "webview_dom_snapshot",
            &json!({}),
            Ok(snapshot.clone()),
            None,
        );
        assert_eq!(
            result["structuredContent"],
            json!({"snapshot":"- button [ref=e1]"})
        );
        let result = tool_result(
            "webview_dom_snapshot",
            &json!({"includeRefs":true}),
            Ok(snapshot.clone()),
            None,
        );
        assert_eq!(result["structuredContent"], snapshot);
    }
}
