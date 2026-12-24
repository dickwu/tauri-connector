//! MCP tool list and instructions, the same in the embedded and the standalone server.

// This file is canonical here; crates/mcp-server/src/mcp_tool_schema.rs is a byte-for-byte
// vendored copy so the standalone crate packages self-contained for crates.io (a parity test
// there fails until you re-copy after editing this file).
// Single import only: the two crates format their copies under editions 2024 and 2021, and the
// two style editions sort multi-item imports differently — two or more imports here make
// `cargo fmt --all -- --check` fail forever.
use serde_json::json;

/// The everyday tools: all that the opt-in `core` profile lists. The others
/// still answer when called by name.
pub const CORE_TOOLS: &[&str] = &[
    "webview_dom_snapshot",
    "webview_search_snapshot",
    "webview_find_element",
    "webview_interact",
    "webview_keyboard",
    "webview_locator",
    "webview_wait_for",
    "webview_act_and_verify",
    "webview_screenshot",
    "webview_execute_js",
    "manage_window",
    "ipc_execute_command",
    "read_logs",
    "debug_mark",
    "debug_snapshot",
    "resources",
    "list_devices",
    // Only the standalone server has it.
    "driver_session",
];

/// Cut a `tools/list` result down to [`CORE_TOOLS`].
pub fn keep_core_tools(list: &mut serde_json::Value) {
    if let Some(tools) = list["tools"].as_array_mut() {
        tools.retain(|tool| CORE_TOOLS.iter().any(|name| tool["name"] == *name));
    }
}

/// Return the list of tool definitions for `tools/list`.
///
/// Clients pass these schemas on to model APIs that refuse `oneOf`, `anyOf` and
/// `allOf` at the root. Which arguments exclude each other is therefore said in
/// the descriptions and checked when the tool runs.
pub fn tool_definitions() -> serde_json::Value {
    let window = json!({ "type": "string", "default": "main" });
    let token = json!({ "type": "string" });
    let since = json!({ "type": "integer", "minimum": 0, "description": "Only entries from this time on (epoch ms)" });
    let since_mark = json!({ "type": "string", "description": "Only entries since this mark (markId from debug_mark)" });
    let limit = json!({ "type": "integer", "minimum": 1, "default": 100 });
    json!({
        "tools": [
            tool_def("workflow_run",
                "Run known steps, strictly in order, inside the app. The run goes on if you disconnect; read it with workflow_get. After a lost reply send the same runKey again: that does not repeat any write. Requires authToken.",
                workflow_run_schema()
            ),
            tool_def("workflow_get",
                "Read a run and its evidence without dispatching anything. Long evidence comes in pages: pass evidenceId, then its evidencePage.nextOffset as offset. Requires authToken.",
                json!({ "type": "object", "properties": {
                    "runId": { "type": "string", "minLength": 1 },
                    "cursor": { "type": "integer", "minimum": 0 },
                    "evidenceId": { "type": "string", "minLength": 1, "description": "An evidence reference of this run" },
                    "offset": { "type": "integer", "minimum": 0, "description": "Byte offset into that evidence" },
                    "include": { "type": "array", "items": { "type": "string", "enum": ["steps", "events", "evidence"] } },
                    "authToken": token
                }, "required": ["runId"], "dependentRequired": { "offset": ["evidenceId"] } })
            ),
            tool_def("workflow_cancel",
                "Stop a run from dispatching further steps. That neither undoes effects nor proves that a write in progress stopped. Requires authToken.",
                json!({ "type": "object", "properties": {
                    "runId": { "type": "string", "minLength": 1 },
                    "authToken": token
                }, "required": ["runId"] })
            ),
            tool_def("workflow_resume",
                "Continue a paused run at its checkpoint (intent continue), or settle an uncertain write by only observing (intent reconcile). Take the revision and checkpointId from workflow_get. Never repeats an uncertain write. Requires authToken.",
                json!({ "type": "object", "properties": {
                    "runId": { "type": "string", "minLength": 1 },
                    "expectedRevision": { "type": "integer", "minimum": 0 },
                    "checkpointId": { "type": "string", "minLength": 1 },
                    "intent": { "type": "string", "enum": ["continue", "reconcile"] },
                    "authToken": token
                }, "required": ["runId", "expectedRevision", "checkpointId", "intent"] })
            ),
            tool_def("workflow_capabilities",
                "What this app's workflow executor supports: operations, conditions, recovery guarantees, and whether authorization is set up. Read it before the first workflow_run.",
                json!({ "type": "object", "properties": { "windowId": { "type": "string" } } })
            ),
            tool_def("app_identity",
                "Identify the running app instance and its project. A restarted app is a new instance; handles from the old one are void. Needs authToken if the app has a token.",
                json!({ "type": "object", "properties": { "authToken": token } })
            ),
            tool_def("runtime_health",
                "Check the connection, the page bridge and the page runtime within a time limit. Never repairs, reloads or repeats anything. Needs authToken if the app has a token.",
                json!({ "type": "object", "properties": {
                    "depth": { "type": "string", "enum": ["transport", "bridge", "runtime"], "default": "runtime", "description": "How far to check" },
                    "timeoutMs": { "type": "integer", "minimum": 100, "maximum": 10000, "default": 2000 },
                    "windowId": window,
                    "authToken": token
                } })
            ),
            tool_def("ipc_capture",
                "Record invoke() calls in a capture session of your own. action start takes windowId and options, and returns once the page hook is ready; status and stop take only the captureSessionId. Other sessions go on. A completed call does not prove that anything was saved. Needs authToken if the app has a token.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["start", "status", "stop"] },
                    "captureSessionId": { "type": "string", "minLength": 1, "description": "Required for status and stop" },
                    "windowId": { "type": "string", "default": "main", "description": "start only" },
                    "options": { "type": "object", "description": "start only. A preview needs the app's permission", "additionalProperties": false, "properties": {
                        "resultPolicy": { "type": "string", "enum": ["metadata", "preview"], "default": "metadata" },
                        "argumentPolicy": { "type": "string", "enum": ["metadata", "preview"], "default": "metadata" },
                        "followPages": { "type": "boolean", "default": false },
                        "commands": { "type": "array", "items": { "type": "string" } }
                    } },
                    "authToken": token
                }, "required": ["action"] })
            ),
            tool_def("ipc_query",
                "Read the redacted events and pending invocations of an ipc_capture session, page by page. Needs authToken if the app has a token.",
                json!({ "type": "object", "properties": {
                    "captureSessionId": { "type": "string", "minLength": 1 },
                    "cursor": { "type": "string", "minLength": 1, "maxLength": 256, "description": "nextCursor of the same session, unchanged" },
                    "invocationId": { "type": "string" },
                    "phase": { "type": "string", "enum": ["started", "succeeded", "failed"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 },
                    "maxBytes": { "type": "integer", "minimum": 1024, "maximum": 65536, "default": 32768 },
                    "authToken": token
                }, "required": ["captureSessionId"] })
            ),
            tool_def("webview_execute_js",
                "Run JavaScript in the page and return its JSON result. Takes an expression, statements (the last expression is the result, e.g. \"const a = 1; a + 1\") or an async function body with return and await. A promise still pending at timeoutMs fails with execution_timeout. If the script may have changed something by then, or the page never answers, the outcome is unknown and the window and the backend are quarantined; see resources.",
                json!({ "type": "object", "properties": {
                    "script": { "type": "string", "minLength": 1 },
                    "timeoutMs": { "type": "integer", "minimum": 1, "maximum": 600000, "default": 30000 },
                    "readOnly": { "type": "boolean", "default": false, "description": "You assert that the script only reads (no writes, IPC or mutating requests), so a lost reply quarantines nothing" },
                    "windowId": window
                }, "required": ["script"] })
            ),
            tool_def("resources",
                "List running operations and quarantines, or release a quarantine. A call whose outcome is unknown quarantines what it may still be changing, such as its window or the backend: reads go on, other calls fail with resource_busy, which names the requestId. A quarantine ends when the page answers after all, or after a minute. To end it sooner, first check the app, then release it.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["list", "release"], "default": "list" },
                    "requestId": { "type": "string", "minLength": 1, "description": "The quarantine to release" },
                    "all": { "type": "boolean", "description": "Release every quarantine" }
                } })
            ),
            tool_def("bridge_status",
                "Which pages are connected to the plugin, their pending evaluations, and the available fallbacks.",
                json!({ "type": "object", "properties": {} })
            ),
            tool_def("webview_screenshot",
                "Take a picture of a window or of one element. The result says if the image became a JPEG or was scaled down to fit into maxBytes. target, source, includeImage, bringToFront and timeoutMs need authToken if the app has a token.",
                screenshot_schema()
            ),
            tool_def("webview_dom_snapshot",
                "Read the page as a compact text tree. Mode ai shows roles, names and @eN refs for the other tools, but no plain text such as paragraphs and messages; accessibility shows that text too, up to 200 characters each, but no refs; structure shows tags and classes. Full ai and accessibility snapshots also list open overlays (modals, dialogs, docks) in an '# overlays:' header and in meta.overlays[], with a selector for a snapshot of each.",
                json!({ "type": "object", "properties": {
                    "mode": { "type": "string", "enum": ["ai", "accessibility", "structure"], "default": "ai" },
                    "selector": { "type": "string", "description": "Only the subtree of this CSS selector" },
                    "maxTokens": { "type": "integer", "minimum": 0, "default": 4000, "description": "Budget for the inline text, 0 = unlimited. The rest goes to files (meta.subtreeFiles[].path), open overlays last; webview_search_snapshot searches all of it" },
                    "noSplit": { "type": "boolean", "default": false, "description": "Same as maxTokens 0" },
                    "includeRefs": { "type": "boolean", "default": false, "description": "Also return the table behind the refs. Refs work without it" },
                    "maxDepth": { "type": "integer", "minimum": 0, "description": "0 = unlimited" },
                    "maxElements": { "type": "integer", "minimum": 0, "description": "0 = unlimited" },
                    "timeBudgetMs": { "type": "integer", "minimum": 1, "maximum": 10000, "default": 1000, "description": "How long the page may walk its DOM" },
                    "reactEnrich": { "type": "boolean", "default": true, "description": "Add React component names" },
                    "followPortals": { "type": "boolean", "default": true, "description": "Join portals to their triggers" },
                    "shadowDom": { "type": "boolean", "default": false },
                    "windowId": window
                } })
            ),
            tool_def("get_cached_dom",
                "Return the page's text and last snapshot from the app's memory. The page is read again if it may have changed since. Use webview_dom_snapshot to choose what to act on.",
                json!({ "type": "object", "properties": {
                    "maxChars": { "type": "integer", "minimum": 1, "default": 20000, "description": "Longest text or HTML to return; full lengths are reported" },
                    "includeHtml": { "type": "boolean", "default": false, "description": "Also return the page's HTML" },
                    "windowId": window
                } })
            ),
            tool_def("webview_find_element",
                "Find elements by CSS, XPath, text or regex. Returns the innermost matches with their refs, and the total count.",
                json!({ "type": "object", "properties": {
                    "selector": { "type": "string", "minLength": 1, "description": "What to look for, in the form strategy names" },
                    "strategy": { "type": "string", "enum": ["css", "xpath", "text", "regex"], "default": "css" },
                    "target": { "type": "string", "enum": ["text", "class", "id", "attr", "all"], "default": "text", "description": "What a regex is matched against" },
                    "limit": { "type": "integer", "minimum": 1, "default": 20 },
                    "windowId": window
                }, "required": ["selector"] })
            ),
            tool_def("webview_get_styles",
                "Computed CSS of an element.",
                json!({ "type": "object", "properties": {
                    "selector": { "type": "string", "minLength": 1, "description": "CSS selector or ref (@e3)" },
                    "properties": { "type": "array", "items": { "type": "string" }, "description": "Only these; without it the answer has every property" },
                    "windowId": window
                }, "required": ["selector"] })
            ),
            tool_def("webview_interact",
                "Act on an element with the mouse, or scroll, check or select. If several elements match, the first visible one is used, with a warning. hover sends the full pointer and mouse sequence, hover-off the leave events that close dropdowns and tooltips; drag simulates pointer or HTML5 drag and drop.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["click", "double-click", "dblclick", "hover", "hover-off", "focus", "scroll", "scroll-into-view", "check", "uncheck", "select", "drag"] },
                    "selector": { "type": "string", "description": "CSS selector or ref (@e3); XPath or text with that strategy" },
                    "strategy": { "type": "string", "enum": ["css", "xpath", "text"], "default": "css" },
                    "x": { "type": "number", "description": "With y, instead of selector" },
                    "y": { "type": "number" },
                    "value": { "type": "string", "description": "select: the option's value or label" },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "default": "down", "description": "scroll" },
                    "distance": { "type": "number", "default": 300, "description": "scroll: pixels" },
                    "targetSelector": { "type": "string", "description": "drag: where to drop" },
                    "targetX": { "type": "number", "description": "drag: with targetY, instead of targetSelector" },
                    "targetY": { "type": "number" },
                    "steps": { "type": "integer", "minimum": 1, "default": 10, "description": "drag: moves on the way" },
                    "durationMs": { "type": "integer", "minimum": 0, "default": 300, "description": "drag" },
                    "dragStrategy": { "type": "string", "enum": ["auto", "pointer", "html5dnd"], "default": "auto", "description": "drag: auto looks at the element's draggable attribute" },
                    "windowId": window
                }, "required": ["action"] })
            ),
            tool_def("webview_keyboard",
                "Type text, fill (replace a field's value; needs selector) or press a key: a character, a named key such as Enter, Tab, Escape, Backspace, Delete, ArrowDown or F5, or a combo like Meta+z or Control+Shift+Z. With selector the target is focused first, also in editors such as Monaco; without it keys go to the focused element. If the page does not handle Backspace, Delete, undo, redo or select-all in an editable field, the default edit is applied and reported as defaultAction. An unknown key fails with invalid_key before anything is sent.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["type", "press", "fill"] },
                    "selector": { "type": "string", "description": "CSS selector or ref (@e3)" },
                    "text": { "type": "string", "description": "type, fill" },
                    "key": { "type": "string", "description": "press" },
                    "modifiers": { "type": "array", "items": { "type": "string", "enum": ["ctrl", "shift", "alt", "meta"] } },
                    "windowId": window
                }, "required": ["action"] })
            ),
            tool_def("webview_wait_for",
                "Wait until all the given conditions hold: an element's state, a text, a URL, the load state or a JavaScript expression. Fails with condition_timeout.",
                json!({ "type": "object", "properties": {
                    "selector": { "type": "string" },
                    "strategy": { "type": "string", "enum": ["css", "xpath", "text"], "default": "css" },
                    "state": { "type": "string", "enum": ["attached", "detached", "visible", "hidden", "enabled", "editable"], "default": "attached", "description": "State of the selector's element" },
                    "text": { "type": "string" },
                    "url": { "type": "string", "description": "Glob matched against location.href" },
                    "loadState": { "type": "string", "enum": ["domcontentloaded", "load"] },
                    "fn": { "type": "string", "description": "Expression, function or body to become truthy, e.g. \"window.appReady === true\"" },
                    "timeout": { "type": "integer", "minimum": 0, "default": 5000, "description": "ms" },
                    "windowId": window
                } })
            ),
            tool_def("webview_locator",
                "Find an element by its role, text, label, placeholder, alt, title, testId and name (all given ones must match) and optionally act on it.",
                json!({ "type": "object", "properties": {
                    "role": { "type": "string" },
                    "name": { "type": "string", "description": "Accessible name" },
                    "text": { "type": "string" },
                    "label": { "type": "string" },
                    "placeholder": { "type": "string" },
                    "alt": { "type": "string" },
                    "title": { "type": "string" },
                    "testId": { "type": "string" },
                    "exact": { "type": "boolean", "default": false, "description": "Whole text instead of a case-insensitive part" },
                    "first": { "type": "boolean" },
                    "last": { "type": "boolean" },
                    "nth": { "type": "integer", "minimum": 0 },
                    "action": { "type": "string", "enum": ["click", "double-click", "hover", "focus", "fill", "type", "select", "check", "uncheck", "scroll-into-view", "text"] },
                    "value": { "type": "string", "description": "Required for fill, type and select (the option's value or label)" },
                    "windowId": window
                } })
            ),
            tool_def("webview_get_pointed_element",
                "The element the user last clicked with Alt+Shift.",
                json!({ "type": "object", "properties": { "windowId": window } })
            ),
            tool_def("webview_select_element",
                "Let the user click an element of the app, without triggering the app's own click, and return it. Without action it starts a selection and waits up to 10 s; start, get and cancel use the same pickerId. After a lost reply use get, or start with the same requestKey; never send a new requestKey for it. Selection, screenshot and cleanup have separate statuses. Needs authToken if the app has a token.",
                connector_client::inspection::picker_schema()
            ),
            tool_def("manage_window",
                "List the windows, or show, resize or focus one. focus also unminimizes and shows it, so a hidden page that failed with window_not_visible or render_frame_timeout renders again; a locked screen must still be unlocked.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["list", "info", "resize", "focus"] },
                    "width": { "type": "integer", "minimum": 1, "description": "Required for resize" },
                    "height": { "type": "integer", "minimum": 1, "description": "Required for resize" },
                    "windowId": window
                }, "required": ["action"] })
            ),
            tool_def("ipc_get_backend_state",
                "Name, identifier and version of the app, its Tauri version, platform and windows.",
                json!({ "type": "object", "properties": {} })
            ),
            tool_def("ipc_execute_command",
                "Call one of the app's Tauri commands through invoke(). ipc_monitor and ipc_get_captured show which ones it uses; an unknown command is an error.",
                json!({ "type": "object", "properties": {
                    "command": { "type": "string", "minLength": 1 },
                    "args": { "type": "object" },
                    "timeoutMs": { "type": "integer", "minimum": 1, "maximum": 600000, "default": 15000 },
                    "windowId": window
                }, "required": ["command"] })
            ),
            tool_def("ipc_monitor",
                "Start or stop recording a window's invoke() calls. Says whether the hook is really installed.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] },
                    "windowId": window
                }, "required": ["action"] })
            ),
            tool_def("ipc_get_captured",
                "The invoke() calls recorded by ipc_monitor.",
                json!({ "type": "object", "properties": {
                    "filter": { "type": "string", "description": "Text anywhere in the entry, ignoring case" },
                    "pattern": { "type": "string", "description": "Regex on the whole entry; overrides filter" },
                    "limit": limit,
                    "since": since,
                    "sinceMark": since_mark
                } })
            ),
            tool_def("ipc_emit_event",
                "Emit a Tauri event to the whole app, so listeners in every window get it.",
                json!({ "type": "object", "properties": {
                    "eventName": { "type": "string", "minLength": 1 },
                    "payload": {}
                }, "required": ["eventName"] })
            ),
            tool_def("read_logs",
                "Read a window's console output.",
                json!({ "type": "object", "properties": {
                    "lines": { "type": "integer", "minimum": 1, "default": 50 },
                    "level": { "type": "string", "description": "error, warn, info, log, debug; comma-separated" },
                    "filter": { "type": "string", "description": "Text anywhere in the entry, ignoring case" },
                    "pattern": { "type": "string", "description": "Regex on the whole entry; overrides filter" },
                    "sinceMark": since_mark,
                    "windowId": window
                } })
            ),
            tool_def("get_setup_instructions",
                "How to add tauri-plugin-connector to a Tauri app. Works without a running app.",
                json!({ "type": "object", "properties": {} })
            ),
            tool_def("list_devices",
                "The running apps this server can reach.",
                json!({ "type": "object", "properties": {} })
            ),
            tool_def("clear_logs",
                "Empty the log files.",
                json!({ "type": "object", "properties": {
                    "source": { "type": "string", "enum": ["console", "ipc", "events", "runtime", "all"], "default": "all" }
                } })
            ),
            tool_def("read_log_file",
                "Read a log of this run, or of the previous one, e.g. after a crash.",
                json!({ "type": "object", "properties": {
                    "source": { "type": "string", "enum": ["console", "ipc", "events", "runtime"] },
                    "previous": { "type": "boolean", "default": false, "description": "Read the previous run's log" },
                    "lines": { "type": "integer", "minimum": 1, "default": 100 },
                    "level": { "type": "string", "description": "As for read_logs; console and runtime only" },
                    "pattern": { "type": "string", "description": "Regex on the whole entry" },
                    "since": since,
                    "sinceMark": since_mark,
                    "windowId": { "type": "string", "description": "Default: every window" }
                }, "required": ["source"] })
            ),
            tool_def("ipc_listen",
                "Start or stop recording Tauri events.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] },
                    "events": { "type": "array", "items": { "type": "string" }, "description": "Event names; required for start. Default for stop: all" },
                    "windowId": { "type": "string", "description": "Only this window's events. Default: the whole app" }
                }, "required": ["action"] })
            ),
            tool_def("event_get_captured",
                "The Tauri events recorded by ipc_listen.",
                json!({ "type": "object", "properties": {
                    "event": { "type": "string", "description": "Exact event name" },
                    "pattern": { "type": "string", "description": "Regex on the whole entry" },
                    "limit": limit,
                    "since": since,
                    "sinceMark": since_mark
                } })
            ),
            tool_def("runtime_get_captured",
                "Failures recorded in the page: window errors, unhandled rejections, failed requests, navigation and resource errors.",
                json!({ "type": "object", "properties": {
                    "kind": { "type": "string", "description": "window_error, unhandledrejection, network, navigation, resource_error; comma-separated" },
                    "level": { "type": "string", "description": "error, warn, info; comma-separated" },
                    "pattern": { "type": "string", "description": "Regex on the whole entry" },
                    "limit": limit,
                    "since": since,
                    "sinceMark": since_mark,
                    "windowId": { "type": "string", "description": "Default: every window" }
                } })
            ),
            tool_def("runtime_clear",
                "Empty the log that runtime_get_captured reads.",
                json!({ "type": "object", "properties": {} })
            ),
            tool_def("artifact_list",
                "List saved artifacts, such as screenshots.",
                json!({ "type": "object", "properties": {
                    "kind": { "type": "string", "description": "e.g. screenshot" },
                    "limit": limit,
                    "authToken": { "type": "string", "description": "List the pictures in the app's memory instead" }
                } })
            ),
            tool_def("artifact_read",
                "Read an artifact; an image comes as an image.",
                json!({ "type": "object", "properties": {
                    "artifact": { "type": "string", "minLength": 1, "description": "artifactId or path" },
                    "includeImage": { "type": "boolean", "default": true },
                    "authToken": { "type": "string", "description": "For pictures in the app's memory, if the app has a token" }
                }, "required": ["artifact"] })
            ),
            tool_def("artifact_compare",
                "Compare two screenshots. Returns pixelsDifferent, percentDifferent (0 to 1) and passed, which is percentDifferent <= threshold. Refuses the same path twice.",
                json!({ "type": "object", "properties": {
                    "before": { "type": "string", "minLength": 1, "description": "artifactId or path" },
                    "after": { "type": "string", "minLength": 1, "description": "artifactId or path" },
                    "threshold": { "type": "number", "minimum": 0, "maximum": 1, "default": 0 },
                    "authToken": { "type": "string", "description": "For pictures in the app's memory, if the app has a token" }
                }, "required": ["before", "after"] })
            ),
            tool_def("artifact_prune",
                "Forget old artifacts and keep the newest.",
                json!({ "type": "object", "properties": {
                    "keep": { "type": "integer", "minimum": 0, "default": 50, "description": "How many of the newest to keep" },
                    "kind": { "type": "string", "description": "Prune only this kind" },
                    "deleteFiles": { "type": "boolean", "default": true, "description": "Also delete their files" },
                    "authToken": { "type": "string", "description": "Prune the pictures in the app's memory instead" }
                } })
            ),
            tool_def("debug_mark",
                "Set a mark in time. Its markId is the sinceMark of the tools that read logs, IPC calls, events and runtime failures.",
                json!({ "type": "object", "properties": { "label": { "type": "string" } } })
            ),
            tool_def("debug_snapshot",
                "The app and bridge state in one call, with the parts you include: DOM, screenshot, logs, IPC calls, events, runtime failures.",
                json!({ "type": "object", "properties": {
                    "includeDom": { "type": "boolean", "default": true },
                    "includeScreenshot": { "type": "boolean", "default": false },
                    "includeLogs": { "type": "boolean", "default": true },
                    "includeIpc": { "type": "boolean", "default": false },
                    "includeEvents": { "type": "boolean", "default": false },
                    "includeRuntime": { "type": "boolean", "default": true },
                    "since": since,
                    "sinceMark": since_mark,
                    "maxTokens": { "type": "integer", "minimum": 0, "default": 4000, "description": "As for webview_dom_snapshot" },
                    "screenshotNameHint": { "type": "string" },
                    "windowId": window
                } })
            ),
            tool_def("webview_act_and_verify",
                "Act on an element, wait for a text or an element, and return what was logged since the action.",
                json!({ "type": "object", "properties": {
                    "action": { "type": "string", "enum": ["click", "fill", "type", "press", "drag", "hover"] },
                    "selector": { "type": "string", "description": "CSS selector or ref (@e3)" },
                    "text": { "type": "string", "description": "fill, type" },
                    "key": { "type": "string", "description": "press" },
                    "targetSelector": { "type": "string", "description": "drag: where to drop" },
                    "waitForSelector": { "type": "string" },
                    "waitForText": { "type": "string" },
                    "timeout": { "type": "integer", "minimum": 0, "default": 5000, "description": "For the wait, in ms" },
                    "verifyDom": { "type": "boolean", "default": false, "description": "Add a snapshot" },
                    "verifyScreenshot": { "type": "boolean", "default": false },
                    "includeLogs": { "type": "boolean", "default": true },
                    "includeIpc": { "type": "boolean", "default": false },
                    "includeRuntime": { "type": "boolean", "default": true },
                    "windowId": window
                }, "required": ["action"] })
            ),
            tool_def("webview_search_snapshot",
                "Search the DOM snapshot with a regex and return the matching lines with context. Mode ai has no plain text such as paragraphs and messages: find that with webview_find_element, strategy text or regex. Reuses a snapshot under 10 s old if the page has not changed.",
                json!({ "type": "object", "properties": {
                    "pattern": { "type": "string", "minLength": 1 },
                    "context": { "type": "integer", "minimum": 0, "maximum": 10, "default": 2, "description": "Lines around a match" },
                    "mode": { "type": "string", "enum": ["ai", "accessibility", "structure"], "default": "ai" },
                    "fresh": { "type": "boolean", "default": false, "description": "Take a new snapshot first" },
                    "windowId": window
                }, "required": ["pattern"] })
            ),
            tool_def("batch_actions",
                "Run several tool calls: in order, in parallel, or as their dependsOn allows. Returns {ok, mode, total, succeeded, failed, skipped, startedAt, durationMs, logs[]} with a status, timing and result or error per action.",
                json!({ "type": "object", "properties": {
                    "actions": { "type": "array", "minItems": 1, "items": { "type": "object", "additionalProperties": false, "properties": {
                        "id": { "type": "string", "description": "Name for dependsOn" },
                        "tool": { "type": "string", "description": "Any tool but batch_actions, driver_session and workflow_*" },
                        "args": { "type": "object", "description": "As in a direct call" },
                        "dependsOn": { "type": "array", "items": { "type": "string" }, "description": "Ids that must succeed first" },
                        "timeoutMs": { "type": "integer", "minimum": 1 },
                        "omitResult": { "type": "boolean", "description": "Leave the result out of the log" }
                    }, "required": ["tool"] } },
                    "mode": { "type": "string", "enum": ["sequential", "parallel"], "default": "sequential", "description": "parallel starts everything that dependsOn allows" },
                    "stopOnError": { "type": "boolean", "default": true, "description": "Skip what has not started after a failure" },
                    "maxParallel": { "type": "integer", "minimum": 1, "description": "Default: unlimited" },
                    "timeoutMs": { "type": "integer", "minimum": 1, "description": "For each action that sets none" },
                    "save": { "type": "string", "description": "Also write the report to this JSON file; best an absolute path" }
                }, "required": ["actions"] })
            ),
        ]
    })
}

/// Strict public workflow schema; deeper semantic limits are enforced by the
/// shared validator (which fields an op takes, reference order, condition depth
/// and resolved value types).
fn workflow_run_schema() -> serde_json::Value {
    let expr = json!({"oneOf":[
        {"type":["string","number","boolean"]},
        {"type":"object","additionalProperties":false,"required":["literal"],"properties":{"literal":{}}},
        {"type":"object","additionalProperties":false,"required":["fromInput"],"properties":{"fromInput":{"type":"object","additionalProperties":false,"required":["key"],"properties":{"key":{"type":"string"}}}}},
        {"type":"object","additionalProperties":false,"required":["fromStep"],"properties":{"fromStep":{"type":"object","additionalProperties":false,"required":["stepId","pointer"],"properties":{"stepId":{"type":"string"},"pointer":{"type":"string"}}}}}
    ]});
    let locator = json!({"type":"object","additionalProperties":false,"required":["by","value"],"properties":{
        "by":{"enum":["role","label","testId","css"]},"value":{"$ref":"#/$defs/expr"},"name":{"$ref":"#/$defs/expr"},"scope":{"$ref":"#/$defs/locator"},
        "entity":{"type":"object","additionalProperties":false,"required":["attribute","value"],"properties":{"attribute":{"type":"string"},"value":{"$ref":"#/$defs/expr"}}}
    }});
    let evidence = json!({"type":"object","additionalProperties":false,"properties":{
        "success":{"const":"summary"},"failure":{"const":"scoped"},"maxInlineBytes":{"type":"integer","minimum":1024,"maximum":65536,"default":16384}
    }});
    let condition_variants = vec![
        schema_variant(
            json!({"kind":{"const":"element"},"target":{"$ref":"#/$defs/locator"},"state":{"enum":["visible","hidden","attached","detached","enabled","editable"]}}),
            &["kind", "target", "state"],
        ),
        schema_variant(
            json!({"kind":{"enum":["valueEquals","textContains"]},"target":{"$ref":"#/$defs/locator"},"expected":{"$ref":"#/$defs/expr"}}),
            &["kind", "target", "expected"],
        ),
        schema_variant(
            json!({"kind":{"const":"attributeEquals"},"target":{"$ref":"#/$defs/locator"},"name":{"type":"string"},"expected":{"$ref":"#/$defs/expr"}}),
            &["kind", "target", "name", "expected"],
        ),
        schema_variant(
            json!({"kind":{"const":"result"},"stepId":{"type":"string"},"pointer":{"type":"string"},"operator":{"enum":["eq","exists","nonEmptyString"]},"expected":{"$ref":"#/$defs/expr"}}),
            &["kind", "stepId", "pointer", "operator"],
        ),
        schema_variant(
            json!({"kind":{"enum":["all","any"]},"conditions":{"type":"array","minItems":1,"maxItems":100,"items":{"$ref":"#/$defs/condition"}}}),
            &["kind", "conditions"],
        ),
    ];
    // Every field once; `oneOf` adds what each op needs.
    let step = json!({"type":"object","additionalProperties":false,"required":["id","op"],"properties":{
        "id":{"type":"string","minLength":1},"op":{"enum":["click","fill","type","press","wait","query","tool"]},
        "target":{"$ref":"#/$defs/locator"},"value":{"$ref":"#/$defs/expr"},"key":{"$ref":"#/$defs/expr"},"condition":{"$ref":"#/$defs/condition"},
        "query":{"type":"object","additionalProperties":false,"required":["kind"],"properties":{"kind":{"enum":["value","text","attribute"]},"name":{"type":"string","description":"Required for attribute"}}},
        "tool":{"enum":["bridge_status","ipc_get_backend_state"]},"args":{"type":"object"},"bindings":{"type":"object","additionalProperties":{"$ref":"#/$defs/expr"}},
        "windowId":{"type":"string","minLength":1},"timeoutMs":{"type":"integer","minimum":1,"maximum":300000},"expect":{"$ref":"#/$defs/condition"},"evidence":{"$ref":"#/$defs/evidence"}
    },"oneOf":[
        {"properties":{"op":{"const":"click"}},"required":["target"]},
        {"properties":{"op":{"enum":["fill","type"]}},"required":["target","value"]},
        {"properties":{"op":{"const":"press"}},"required":["key"]},
        {"properties":{"op":{"const":"wait"}},"required":["condition"]},
        {"properties":{"op":{"const":"query"}},"required":["target","query"]},
        {"properties":{"op":{"const":"tool"}},"required":["tool","args"]}
    ]});
    json!({"type":"object","required":["spec"],"properties":{
        "waitMs":{"type":"integer","minimum":0,"maximum":30000,"default":1000,"description":"How long this reply may wait for the run"},
        "authToken":{"type":"string","description":"Never put it in spec"},
        "spec":{"type":"object","additionalProperties":false,"required":["schemaVersion","runKey","steps"],"properties":{
            "schemaVersion":{"const":1},"runKey":{"type":"string","minLength":1,"maxLength":1024},"mode":{"const":"strict","default":"strict"},"schedule":{"const":"sequential","default":"sequential"},
            "windowId":{"type":"string","minLength":1,"default":"main"},"inputs":{"type":"object"},"deadlineMs":{"type":"integer","minimum":1,"maximum":300000,"default":60000},
            "defaults":{"type":"object","additionalProperties":false,"properties":{"stepTimeoutMs":{"type":"integer","minimum":1,"maximum":300000,"default":10000},"locatorTimeoutMs":{"type":"integer","minimum":1,"maximum":300000,"default":3000},"pollIntervalMs":{"type":"integer","minimum":10,"maximum":1000,"default":100},"failureEvidenceGraceMs":{"type":"integer","minimum":0,"maximum":2000,"default":2000}}},
            "evidence":{"$ref":"#/$defs/evidence"},"steps":{"type":"array","minItems":1,"maxItems":100,"items":step},"goal":{"$ref":"#/$defs/condition"}
        }}
    },"$defs":{"expr":expr,"locator":locator,"condition":{"oneOf":condition_variants},"evidence":evidence}})
}

fn schema_variant(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    json!({"type":"object","additionalProperties":false,"required":required,"properties":properties})
}

/// The fields that can need `authToken` have no `default`: some clients send
/// every default they see, and any of these fields makes an app with a token ask
/// for it.
fn screenshot_schema() -> serde_json::Value {
    json!({ "type": "object", "properties": {
        "selector": { "type": "string", "description": "Only this element: CSS selector or ref (@e3)" },
        "target": { "$ref": "#/$defs/locator", "description": "Only this element: a semantic locator. Not together with selector" },
        "source": { "type": "string", "enum": ["auto", "webview_native", "window_native", "dom_rendering"], "description": "Any but auto (the default) never falls back to another. window_native: not on Windows" },
        "format": { "type": "string", "enum": ["png", "jpeg", "jpg", "webp"], "description": "Default jpeg; with target, source, includeImage, bringToFront or timeoutMs png, or jpeg if a PNG exceeds maxBytes" },
        "quality": { "type": "integer", "minimum": 1, "maximum": 100, "default": 80 },
        "maxWidth": { "type": "integer", "minimum": 1, "maximum": 4294967295u64 },
        "maxBytes": { "type": "integer", "minimum": 1, "default": 3145728, "description": "An image over 3145728 bytes is left out of the result: raise this only together with save" },
        "annotate": { "type": "boolean", "default": false, "description": "Number the elements that have refs: label [N] is @eN" },
        "save": { "type": "boolean", "default": false, "description": "Also keep it as an artifact" },
        "outputDir": { "type": "string" },
        "nameHint": { "type": "string" },
        "includeImage": { "type": "boolean", "description": "Default true" },
        "bringToFront": { "type": "boolean", "description": "First unminimize, show and focus the window, for a page that fails with window_not_visible. A locked screen (screen_locked) must be unlocked by hand" },
        "timeoutMs": { "type": "integer", "minimum": 1, "maximum": 30000, "description": "Default 10000" },
        "windowId": { "type": "string", "default": "main" },
        "authToken": { "type": "string" }
    }, "$defs": { "locator": { "type": "object", "additionalProperties": false, "required": ["by", "value"], "properties": {
        "by": { "enum": ["role", "label", "testId", "css"] },
        "value": { "type": "string", "minLength": 1 },
        "name": { "type": "string", "minLength": 1 },
        "scope": { "$ref": "#/$defs/locator" },
        "entity": { "type": "object", "additionalProperties": false, "required": ["attribute", "value"], "properties": {
            "attribute": { "type": "string", "minLength": 1 },
            "value": { "type": "string", "minLength": 1 }
        } }
    } } } })
}

fn tool_def(
    name: &str,
    description: &str,
    mut input_schema: serde_json::Value,
) -> serde_json::Value {
    // The servers refuse arguments they do not know.
    input_schema["additionalProperties"] = json!(false);
    json!({ "name": name, "description": description, "inputSchema": input_schema })
}

const LOOP: &str = "Inspect and drive the running Tauri v2 app.\n\
    Loop: webview_dom_snapshot returns the page with @eN refs; act with webview_interact, webview_keyboard or webview_locator; check with webview_wait_for, read_logs or webview_screenshot. After the page changed take a new snapshot, because the ref of an element that changed or is gone fails with stale_ref.\n\
    Big pages: what exceeds maxTokens goes to files (meta.subtreeFiles[].path). Search all of it with webview_search_snapshot instead of raising maxTokens.\n\
    Overlays: open modals and floating windows are in the '# overlays:' header and in meta.overlays[], focused first. Take a snapshot of just one with selector: meta.overlays[i].selector. A modal that is in neither may be a window of its own: manage_window(action: 'list'), then pass its windowId. Most tools take windowId (default 'main').\n\
    Debugging: debug_snapshot returns state, DOM, logs and page failures in one call; webview_act_and_verify acts, waits and returns what was logged.\n";

/// The `instructions` of the `initialize` result, for the full or the `core`
/// tool list.
pub fn server_instructions(core: bool) -> String {
    let rest = if core {
        "This server lists only its core tools. IPC and event capture, workflows, batches, artifacts and element picking come back without tools=core in its URL or TAURI_CONNECTOR_MCP_TOOLS=core in its environment."
    } else {
        "Backend: ipc_monitor and ipc_get_captured show invoke() calls, ipc_execute_command makes one; ipc_listen and event_get_captured show Tauri events; runtime_get_captured shows page errors, unhandled rejections and failed requests.\n\
        Known steps: workflow_run executes them in the app (see workflow_capabilities). The run survives a disconnect, workflow_get reads it, and an uncertain write is never repeated; workflow_resume goes on at a checkpoint. batch_actions is simpler: it runs tool calls in order, in parallel or by dependsOn, without those guarantees.\n\
        authToken is the token the app was started with; the standalone server adds the one from TAURI_CONNECTOR_WORKFLOW_TOKEN itself.\n\
        Setup problems: get_setup_instructions, or run `tauri-connector doctor` in the project."
    };
    format!("{LOOP}{rest}")
}
