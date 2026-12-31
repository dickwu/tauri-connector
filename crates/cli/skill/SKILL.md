---
name: tauri-connector
version: 0.18.2
description: "Inspect, drive, debug and review running Tauri v2 desktop apps. Use this skill to click, type, fill forms, drag, read the DOM or take screenshots in a Tauri window; to debug console logs, IPC (invoke) calls, Tauri events or runtime errors; to review component trees, accessibility, IPC contracts or visual changes; to test user flows; and to add tauri-plugin-connector to a project. Also triggers on: DOM snapshots, @eN element refs, webview interaction, drag-and-drop, Tauri app testing, visual regression, or any mention of the tauri-connector CLI or MCP tools. If a Tauri app is involved, use this skill."
allowed-tools:
  - Bash
  - Read
  - Glob
  - Grep
---

# Tauri Connector

Inspect, drive, debug and review a running Tauri v2 app. The app embeds `tauri-plugin-connector`, which starts a WebSocket server and an MCP server together with the app.

## Choose a path

| Path | Use it when |
|---|---|
| MCP tools (`webview_*`, `ipc_*`, ...) | They are in your tool list. No shell round trip |
| CLI `tauri-connector` | There are no MCP tools and `which tauri-connector` finds it |
| Bun scripts in `scripts/` next to this file | Neither works and `bun` is installed ([list](references/cli-commands.md#bun-scripts)) |

MCP and CLI drive the same plugin and run the same actions. This file shows both; use one.

If nothing connects, run `tauri-connector doctor` in the project and follow its `Fix:` lines. Keep the default MCP URL when `doctor` reports a session override. For a first installation read [SETUP.md](SETUP.md).

## Find the right app and window

- Several apps can run at once, and ports 9555 (WebSocket) and 9556 (MCP) are only defaults. `tauri-connector status` omits exited PIDs and lists apps with project, PID and ports. Select one with `--project <name>`, `--app-id <identifier>` or `--port <port>`. Over MCP, `app_identity` tells which app answers.
- Each window has its own DOM, refs and console log. List the labels with `manage_window(action: "list")` or `tauri-connector windows`, then pass `windowId` on every call (`workflow_run`: in its `spec`; CLI: `--window-id`). The default is `main`.

## The loop: snapshot, act, verify

```bash
# MCP
webview_dom_snapshot()                                             # UI tree with @eN refs
webview_interact(action: "click", selector: "@e5")
webview_wait_for(text: "Saved", timeout: 5000)

# CLI
tauri-connector snapshot -i                                        # -i gives refs
tauri-connector click @e5
tauri-connector wait --text "Saved"
```

An element keeps its ref as long as it does not change, over any number of snapshots. New and changed elements get new numbers, and a window never uses a number twice while the app runs. So an old `@e5` still works, or the call fails; it never means another element. Read refs from the output and never guess them. Take a new snapshot after an action that changes the page, to see what is there now, and after a restart of the app, because the numbers then start again. Take one after scrolling a virtual list too: it may reuse its rows, and a "Delete" button that keeps its ref may then sit in another row. With a plugin up to 0.17.12 each snapshot counts from `e0` again, so use only the refs of the last one. It gives password and date fields no ref: use CSS there, such as `input[type=password]`.

To act and verify in one call, and get a verdict with the new logs:

```bash
webview_act_and_verify(action: "click", selector: "@e5", waitForText: "Saved", includeIpc: true)
tauri-connector act click @e5 --wait-text "Saved" --logs --ipc --runtime
```

Always give a wait condition. Without one the verdict is `inconclusive`.

### Rules that prevent mistakes

1. **Read the outcome before you repeat anything.** An error carries `execution`, `effect` and `error.code`:

   | Outcome | Meaning | Next step |
   |---|---|---|
   | `not_dispatched` | Nothing ran | Fix the cause and send it again |
   | `failed`, `effect: none` | It failed and changed nothing | Fix the cause and send it again |
   | `failed`, `effect: possible` | It failed but may have changed something | Check the app first |
   | `outcome_unknown` | It was sent and the answer was lost | Never repeat it blindly. Look at the app with a snapshot, screenshot or logs, then decide |

2. **`stale_ref` means the element is gone or changed.** Take a new snapshot and choose the target again. Do not fall back to an old selector. `ref_not_cached` means there is no such ref: take a snapshot.
3. **`resource_busy` means nothing ran.** Either another command holds the window (`holders`) or an unknown outcome quarantined it (`quarantines`). Reads such as snapshots and screenshots still work during a quarantine. It ends by itself when the page answers after all, at the latest after 60 s. If the app is in a good state, end it with `resources(action: "release", requestId: "...")` or `tauri-connector resources release <requestId>`.
4. **A wait that times out is an error**, `condition_timeout`, and the CLI exits non-zero.
5. **`window_not_visible`**: call `manage_window(action: "focus")` or `tauri-connector windows focus`, then retry. **`screen_locked`**: ask the user to unlock the screen.
6. **An empty log proves nothing unless you were capturing.** Start IPC and event capture before the action you want to see.

All codes and symptoms: [references/troubleshooting.md](references/troubleshooting.md).

## Look

Prefix the CLI column of the tables below with `tauri-connector`.

| Goal | MCP | CLI |
|---|---|---|
| Page tree with refs | `webview_dom_snapshot()` | `snapshot -i` |
| One region | `webview_dom_snapshot(selector: ".panel")` | `snapshot -i -s ".panel"` |
| Search the tree | `webview_search_snapshot(pattern: "submit")` | `snapshot -i --no-split`, then `grep` |
| Find a message or any other text, with refs | `webview_find_element(selector: "Order saved", strategy: "text")` | `find "Order saved" -s text` |
| One property | `webview_execute_js(script: "...", readOnly: true)` | `get text @e7` (also `value`, `html`, `attr`, `box`, `count`, `url`, `title`) |
| Computed styles | `webview_get_styles(selector: ".error", properties: ["color"])` | `get styles ".error"` |
| Screenshot | `webview_screenshot(save: true, nameHint: "form")` | `screenshot /tmp/form.png` |
| Screenshot with ref labels | `webview_screenshot(annotate: true)` after a snapshot | `screenshot --annotate` after `snapshot -i` |

- Snapshots have a budget of 4000 tokens. Larger parts go to files listed in `meta.subtreeFiles[].path`; read those or search. Searching costs less than raising `maxTokens`. `maxTokens: 0` (CLI `--no-split`) returns every row inline.
- A search may reuse a snapshot that is a few seconds old if nothing changed since. `fresh: true` always reads the page again.
- **A snapshot with refs has no plain text.** A paragraph, a message or a list item is a row without its text, such as `- p`, so a search does not find it. Look for a text with `webview_find_element`. To read the texts, use `mode: "accessibility"` (CLI: `snapshot` without `-i`).
- A snapshot shows states such as `checked`, but not the value of an input, nor what is inside iframes, shadow roots and [hidden parts](references/snapshot-budget.md#what-the-text-leaves-out). Some dialogs hide the page behind them in this way. Read a value with `get value @e3` or with `webview_execute_js`.
- Open modals and floating windows are listed first, in a `# overlays:` line and in `meta.overlays[]`. Pass an overlay's `selector` to snapshot only that one. If a dialog is missing there, it is probably another Tauri window.

More: [references/snapshot-budget.md](references/snapshot-budget.md).

## Act

| Goal | MCP | CLI |
|---|---|---|
| Click, double-click, hover, focus | `webview_interact(action: "click", selector: "@e5")` (or `double-click`, `hover`, `focus`) | `click @e5`, `dblclick`, `hover`, `focus` |
| Replace a field's value | `webview_keyboard(action: "fill", selector: "@e3", text: "Ann")` | `fill @e3 "Ann"` |
| Type key by key | `webview_keyboard(action: "type", selector: "@e3", text: "Ann")` | `type @e3 "Ann"` |
| Press a key | `webview_keyboard(action: "press", key: "Meta+z")` | `press Enter` |
| Checkbox or switch | `webview_interact(action: "check", selector: "@e10")` (or `uncheck`) | `check @e10`, `uncheck @e10` |
| `<select>` | `webview_interact(action: "select", selector: "@e6", value: "Canada")` | `select @e6 "Canada"` |
| Scroll | `webview_interact(action: "scroll", direction: "down", distance: 300)` | `scroll down 300 --selector ".list"` |
| Bring into view | `webview_interact(action: "scroll-into-view", selector: "@e20")` | `scrollintoview @e20` |
| Drag | `webview_interact(action: "drag", selector: "@e3", targetSelector: "@e7")` | `drag @e3 @e7` |
| By role or name, without a ref | `webview_locator(role: "button", name: "Save", action: "click")` | `locator --role button --name Save --action click` |
| Resize a window | `manage_window(action: "resize", width: 1024, height: 768)` | `resize 1024 768` |

A selector is an `@eN` ref or CSS. If it matches several elements, `webview_interact` acts on the first visible one and says so in `matchCount` and a warning; `webview_keyboard` refuses unless exactly one is visible. If a drag does nothing, name the strategy (`pointer` or `html5dnd`) and raise the steps.

## Debug

Start with one call that collects app state, DOM, errors and runtime failures:

```bash
debug_snapshot(includeIpc: true, includeScreenshot: true)
tauri-connector debug snapshot --dom --logs --runtime --ipc --screenshot
```

| Goal | MCP | CLI |
|---|---|---|
| Console errors | `read_logs(level: "error,warn", lines: 100)` | `logs -l error,warn -n 100` |
| Uncaught errors, failed requests | `runtime_get_captured(level: "error")` | `runtime -l error` |
| IPC calls | `ipc_monitor(action: "start")`, act, `ipc_get_captured(pattern: "save_")` | `ipc monitor`, act, `ipc captured -p "save_"` |
| Call one command | `ipc_execute_command(command: "greet", args: {"name": "Ann"})` | `ipc exec greet -a '{"name":"Ann"}'` |
| Tauri events | `ipc_listen(action: "start", events: ["saved"])`, act, `event_get_captured()` | `events listen saved`, act, `events captured` |
| Run JavaScript | `webview_execute_js(script: "document.title")` | `eval "document.title"` |
| App, windows, versions | `ipc_get_backend_state()` | `state` |
| Log of the previous run | `read_log_file(source: "console", previous: true)` | `logs --previous` |

- `pattern` is a regular expression and `filter` a substring. Both are matched against the whole log entry, not only the message or command name.
- To see only what an action caused, call `debug_mark` first and pass the returned `markId` as `sinceMark`.
- Stop with `ipc_monitor(action: "stop")` and `ipc_listen(action: "stop")` when you are done.

Recipes: [references/debug-playbook.md](references/debug-playbook.md).

## Review

- **Visual change**: `downscale.applied` includes requested resizing. Save a screenshot before and one after, then `artifact_compare(before: "<id>", after: "<id>")` or `tauri-connector artifacts compare <id> <id>`. Look at both images before you call it a regression.
- **Accessibility**: `webview_dom_snapshot(mode: "accessibility")` or `tauri-connector snapshot --mode accessibility`.
- **IPC contract**: monitor IPC, walk through the flow, and check command names, arguments, errors and duplicates.
- **Components**: `ai` snapshots name React components and place portals under their trigger.

Recipes: [references/code-review-playbook.md](references/code-review-playbook.md).

## Known steps: run a workflow

When you already know the steps, send them as one spec. The app finds each target, acts, checks each condition, and never repeats an uncertain write. The host needs a workflow token ([SETUP.md](SETUP.md), Step 6b); `workflow_capabilities` shows whether it is configured. The CLI and the standalone MCP server read it from `TAURI_CONNECTOR_WORKFLOW_TOKEN`; the embedded MCP server takes it as `authToken`, next to `spec`.

```bash
tauri-connector workflow capabilities
tauri-connector workflow run steps.json --wait-ms 30000       # MCP: workflow_run(spec: {...}, waitMs: 30000)
tauri-connector workflow get <runId> --include evidence       # MCP: workflow_get(runId: "...", include: ["evidence"])
```

- `runKey` in the spec names the run. If the answer is lost, send the identical spec again or read the run by `runId`. Never submit an uncertain write under a new key.
- Read `status`, `goalStatus` and `allowedNextActions` in the report. Over MCP, a paused or unknown run is not marked as an error. CLI exit codes: 0 completed, 1 failed or cancelled, 2 unfinished or unknown.
- Targets are role, label, test id or CSS locators that match exactly one element. `@eN` refs and custom JavaScript are not accepted.
- Keep tokens and passwords out of the spec.

Spec format: [mcp-tools.md](references/mcp-tools.md#workflow-tools). Example: [upgrade-and-smoke.md](references/upgrade-and-smoke.md#example-workflow).

## Several calls at once

`batch_actions` and `tauri-connector batch <file>` run a list of MCP tool calls and return one log. Use `parallel` with `dependsOn` to collect evidence after an action:

```json
{ "mode": "parallel", "actions": [
  { "id": "open", "tool": "webview_interact", "args": { "action": "click", "selector": "@e5" } },
  { "id": "shown", "tool": "webview_wait_for", "args": { "selector": ".modal" }, "dependsOn": ["open"] },
  { "tool": "read_logs", "args": { "level": "error" }, "dependsOn": ["shown"] },
  { "tool": "webview_screenshot", "args": { "save": true }, "dependsOn": ["shown"] }
] }
```

A failed action skips everything after it unless `stopOnError` is false (CLI `--continue-on-error`).

## Where to look next

| File | Read it for |
|---|---|
| [SETUP.md](SETUP.md) | Installing the plugin, MCP configuration, ports, tokens |
| [references/mcp-tools.md](references/mcp-tools.md) | Every MCP tool: parameters, defaults, results |
| [references/cli-commands.md](references/cli-commands.md) | Every CLI command and flag, exit codes, Bun scripts |
| [references/troubleshooting.md](references/troubleshooting.md) | Error codes, and symptoms with their fix |
| [references/snapshot-budget.md](references/snapshot-budget.md) | Split snapshots, overlays, floating windows |
| [references/debug-playbook.md](references/debug-playbook.md) | Step-by-step debugging recipes |
| [references/code-review-playbook.md](references/code-review-playbook.md) | Review recipes and checklists |
| [references/upgrade-and-smoke.md](references/upgrade-and-smoke.md) | Upgrading the plugin in an app and testing it |

These files describe the version in the frontmatter above. If `tauri-connector --version` shows a newer one, read the copies in the binary: `tauri-connector skills list`, then `tauri-connector skills get mcp-tools`.
