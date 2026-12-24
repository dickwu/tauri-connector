# Debug Playbook

Recipes for common problems in Tauri apps. Each shows MCP tools; the CLI column of the tables in [SKILL.md](../SKILL.md) has the same commands for the shell.

## Start here: one call

```bash
debug_snapshot(includeIpc: true, includeScreenshot: true)
tauri-connector debug snapshot --dom --logs --runtime --ipc --screenshot
```

If you know which action fails, do it in one call that also collects everything logged since:

```bash
webview_act_and_verify(action: "click", selector: "@e5", waitForText: "Saved", includeIpc: true, verifyScreenshot: true)
tauri-connector act click @e5 --wait-text "Saved" --logs --ipc --runtime --screenshot
```

Both contain only the IPC calls that were recorded, so call `ipc_monitor(action: "start")` or run `tauri-connector ipc monitor` before the problem occurs. The recipes are for the cases where this does not show the cause.

## 1. The app crashes or shows a blank window

```bash
ipc_get_backend_state()                                             # does the app answer, and which windows does it have?
read_logs(level: "error", lines: 50)
webview_execute_js(script: "({url: location.href, state: document.readyState, elements: document.querySelectorAll('*').length})", readOnly: true)
webview_screenshot(save: true, nameHint: "blank")
read_log_file(source: "console", previous: true, level: "error")    # the run before a crash or restart
```

If the app does not answer, run `tauri-connector doctor`. A Rust panic is in the terminal that runs the app, not in these logs.

Common causes:

- The frontend's dev server is not running, so the window's URL does not load.
- The bundle has a syntax error, or an import fails. Both are in the console.
- A Tauri command is refused because its permission is missing in `capabilities/`.
- The frontend uses `window.__TAURI__`, but `app.withGlobalTauri` is not set in `tauri.conf.json`.

## 2. A click does nothing

```bash
webview_dom_snapshot()
ipc_monitor(action: "start")
webview_act_and_verify(action: "click", selector: "@e5", waitForText: "Saved", includeIpc: true, verifyDom: true)
ipc_monitor(action: "stop")
```

| What you see | Likely cause |
|---|---|
| `mismatch: true` and `hit` in the click's result | Another element covers the target |
| `not_actionable` | The element is disabled or invisible; `reason` says which |
| No IPC call | The handler is not attached, or it belongs to another element |
| An IPC call with `status: "failed"` and `error` | The Rust command fails |
| An IPC call that stays `started` | The Rust command hangs or is slow |
| An IPC call that `succeeded`, but the page stays the same | The frontend does not update its state |
| A console error | An exception in the handler |

## 3. A form cannot be submitted

```bash
webview_dom_snapshot(selector: "form")
webview_execute_js(script: "[...document.querySelectorAll('form :invalid')].map(e => ({name: e.name || e.id, message: e.validationMessage}))", readOnly: true)
ipc_monitor(action: "start")
webview_interact(action: "click", selector: "@e8")
ipc_get_captured(limit: 10)
webview_find_element(selector: "required|invalid|error", strategy: "regex")
webview_find_element(selector: "error|invalid", strategy: "regex", target: "class")
read_logs(level: "error", lines: 10)
```

The two calls of `webview_find_element` look for messages, by their text and by their class. They return hidden ones too: look at `visible`. A snapshot with refs does not show [such texts](snapshot-budget.md#plain-text).

Read a single field with `tauri-connector get value @e3`. If you submit with `webview_keyboard(action: "press", key: "Enter")` and the browser refuses because a field is invalid, `warning` names the field and the reason.

## 4. An IPC call is slow

```bash
ipc_monitor(action: "start")
webview_interact(action: "click", selector: "@e5")
webview_wait_for(selector: ".result", timeout: 30000)
ipc_get_captured(limit: 20)
```

`duration_ms` says how long a call took; `status: "started"` means that it still runs. To try one command alone, use `tauri-connector ipc exec <command> -a '<args>' --timeout 60000`.

## 5. A Tauri event does not arrive

```bash
ipc_listen(action: "start", events: ["order:saved", "order:failed"])
webview_interact(action: "click", selector: "@e5")
event_get_captured(limit: 20)
ipc_listen(action: "stop")
```

- **The event is in the list**: it is sent. Look at the listener in the frontend: is the name the same, is it registered before the event, does it listen in the right window?
- **It is not**: the code that emits it did not run, or it uses another name. Check the IPC call that should cause it, and the Rust code.

To test only the listener, send the event yourself: `ipc_emit_event(eventName: "order:saved", payload: {"id": 1})`.

## 6. The page is wrong after a navigation

```bash
webview_interact(action: "click", selector: "@e5")
webview_wait_for(url: "**/orders*", selector: ".orders-page", state: "visible", timeout: 10000)
webview_dom_snapshot()
runtime_get_captured(kind: "navigation,window_error,unhandledrejection", limit: 20)
```

If the link loads a new document, the wait can fail with `observation_failed` because its page went away: call it again. Look for elements that are missing, or left over from the page before, and take a new snapshot before you use refs.

## 7. Drag and drop does not work

```bash
webview_interact(action: "drag", selector: "@e3", targetSelector: "@e7")
webview_interact(action: "drag", selector: "@e3", targetSelector: "@e7", dragStrategy: "pointer", steps: 20, durationMs: 800)
webview_dom_snapshot()
```

| Library | `dragStrategy` |
|---|---|
| dnd-kit, react-beautiful-dnd and @hello-pangea/dnd, sliders, resize handles, SortableJS with `forceFallback` | `pointer` |
| Elements with `draggable="true"`, SortableJS by default, react-dnd with its HTML5 backend | `html5dnd` |

- **Nothing moves**: try the other strategy.
- **The drag starts but does not count**: use more `steps`. Many libraries wait until the pointer has moved some pixels.
- **`dropped: false`**: the element at the end point does not accept the drag, and the error says why. Take a new snapshot, because a list that sorts itself during the drag may have changed, and choose another `targetSelector`.
- **It lands in the wrong place**: use more `steps` and a longer `durationMs`.

## 8. The app gets slower over time

Measure, repeat the action that may leak, and measure again:

```bash
webview_execute_js(script: "({heap: performance.memory?.usedJSHeapSize, nodes: document.querySelectorAll('*').length})", readOnly: true)

# ten times:
webview_interact(action: "click", selector: "@e5")
webview_wait_for(selector: ".ant-modal", state: "visible", timeout: 3000)
webview_interact(action: "click", selector: ".ant-modal-close")
webview_wait_for(selector: ".ant-modal", state: "hidden", timeout: 3000)
```

`heap` exists only on Windows (WebView2); the WebViews of macOS and Linux do not tell it. A growing number of nodes means that something stays in the page. Popups are often the reason:

```bash
webview_execute_js(script: "[...document.body.children].map(e => e.tagName + ' ' + (e.getAttribute('class') || ''))", readOnly: true)
```

Elements that were removed from the page but are still in memory cannot be seen from JavaScript. For those use the Memory tab of the devtools.

## 9. Too many console errors

```bash
debug_mark(label: "before")                                          # returns markId
webview_interact(action: "click", selector: "@e5")
read_logs(level: "error", sinceMark: "<markId>")                     # only what this action caused
runtime_get_captured(level: "error", sinceMark: "<markId>")
read_logs(level: "error", pattern: "TypeError", lines: 200)
read_log_file(source: "console", level: "error", previous: true)     # was it there before the restart?
```

Start with the oldest error after the mark. The later ones are often its consequences.

## 10. Several windows

```bash
manage_window(action: "list")
webview_dom_snapshot(windowId: "settings")
read_logs(windowId: "settings", lines: 50)
webview_screenshot(windowId: "settings")
```

Every tool that works on a page takes `windowId`; the default is `main`. Refs belong to the window whose snapshot gave them. Start `ipc_monitor` in each window you want to watch.

## 11. A known flow that must not run twice

If the steps are known (open the dialog, fill, save, check the row), run them as a [workflow](mcp-tools.md#workflow-tools). It survives slow steps and lost connections without submitting twice.

1. **Check that it can run.** `tauri-connector workflow capabilities` must show `authentication.configured: true`; if not, see [SETUP.md](../SETUP.md), Step 6b.
2. **Collect the locators.** Use `role` with `name`, `label`, `testId` or `css`, and a `scope` such as the dialog when a name occurs twice. `@eN` refs are not accepted.

   ```bash
   webview_dom_snapshot(mode: "accessibility")                      # roles and names
   webview_search_snapshot(pattern: "data-testid", mode: "structure")
   ```

3. **Run it.** The next step starts only when the `expect` of the one before holds.

   ```bash
   tauri-connector workflow run flow.json --wait-ms 30000
   tauri-connector workflow get <runId> --include steps,events,evidence
   ```

4. **Read the report.** `status`, `reason`, `blockedStep` and `blockedOutcome.error.code` tell where and why it stopped ([error codes](troubleshooting.md#error-codes)). `coverage.truncated: true` means that evidence is missing from the answer: read it with `workflow get <runId> --evidence-id <id>`, then with `--offset` and the `evidencePage.nextOffset` of the last answer, until that is `null`.
5. **Continue instead of starting again.**

   | Situation | Next step |
   |---|---|
   | The answer to `run` was lost | Send the same spec with the same `runKey`. You get the run that exists. A changed spec with an old key fails with `run_key_conflict` |
   | `paused`, and `allowedNextActions` has `continue` | `tauri-connector workflow resume <runId> --expected-revision <n> --checkpoint-id <id> --intent continue` |
   | `outcome_unknown` | The same with `--intent reconcile`. It checks the expected state again and never repeats the action |
   | `resource_busy` | Another command holds the window, or an unknown outcome closed it: [Busy windows](troubleshooting.md#busy-windows-and-quarantines) |

A passed `expect` shows what the page displays. Whether data was stored needs a check of its own, for example in the database. `ipc_get_backend_state` says nothing about that.
