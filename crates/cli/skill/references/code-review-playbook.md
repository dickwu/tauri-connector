# Code Review Playbook

Recipes for checking a change in the running app, beyond reading the code. Each shows MCP tools; the tables in [SKILL.md](../SKILL.md) have the CLI commands.

## Quick check

```bash
webview_screenshot(save: true, nameHint: "after")
webview_dom_snapshot(mode: "accessibility")
read_logs(level: "error,warn", lines: 50)
runtime_get_captured(level: "error")
ipc_monitor(action: "start")
# use the changed feature
ipc_get_captured(limit: 20)
ipc_monitor(action: "stop")
```

## 1. Visual changes

Take the same picture before and after the change, with the same window size, `source` and `format`, and compare them:

```bash
manage_window(action: "resize", width: 1280, height: 800)
webview_screenshot(save: true, nameHint: "orders-before")            # artifact.artifactId is the id
# apply the change, open the same page again
webview_screenshot(save: true, nameHint: "orders-after")
artifact_compare(before: "<id>", after: "<id>", threshold: 0.001)
```

A difference is a hint, not a verdict: times, animations and test data change too. Look at both pictures, and measure what looks different:

```bash
webview_get_styles(selector: ".header", properties: ["height", "padding", "background-color"])
```

Look for shifted or missing elements, changed colours, fonts and spacing, clipped content and new scrollbars. Repeat it with a narrow window, for example 768 wide. `resized: false` in the answer means that the window refused the size.

## 2. Accessibility

```bash
webview_dom_snapshot(mode: "accessibility")
webview_dom_snapshot(mode: "accessibility", selector: "form")
webview_search_snapshot(pattern: "required|invalid", mode: "accessibility")
webview_find_element(selector: "[aria-live], [role=status], [role=alert]")
```

- [ ] Every button, link and field has a role and a useful name. A line with a role but without a name in quotes has none.
- [ ] Form fields have labels, required fields show `required`, and an error message belongs to its field (`description=`).
- [ ] Headings go down one level at a time (`level=`).
- [ ] There are landmarks: `banner`, `navigation`, `main`, `contentinfo`.
- [ ] Lists are `list` and `listitem`. Images have an `alt` text, or `role="presentation"` if they are decoration.
- [ ] What opens and closes shows `expanded`. Dialogs show `modal` and keep the focus inside.
- [ ] Whatever can be clicked can be reached with the keyboard: it is a native control or has a `tabindex`.
- [ ] Status messages are in a live region.

## 3. Components

```bash
webview_dom_snapshot()
webview_search_snapshot(pattern: "portal", context: 2)
```

- [ ] React components have real names, not `Anonymous` or `_default`. A production build shortens them.
- [ ] Menus, selects and dialogs appear under their trigger, marked `portal`. One whose trigger has no `aria-controls` or `aria-owns` stays where it is in the DOM, mostly at the end of `body`.
- [ ] Closed popups are gone from the page.
- [ ] Long lists are virtual (`virtual-scroll`).

## 4. IPC contract

```bash
clear_logs(source: "ipc")
ipc_monitor(action: "start")
# walk through the flow
ipc_get_captured(limit: 100)
ipc_monitor(action: "stop")
```

- [ ] Each command exists and gets all its arguments with the right types.
- [ ] No unexpected `error`.
- [ ] No call twice for one action, and none that nobody needs.
- [ ] `duration_ms` is reasonable, and dependent calls come after what they depend on.

Try wrong arguments directly. The commands really run, so use test data:

```bash
ipc_execute_command(command: "update_user", args: {})
ipc_execute_command(command: "update_user", args: {"id": -1})
ipc_execute_command(command: "update_user", args: {"id": "not-a-number"})
```

Each should fail with a message that helps the user. A command that fails does not block the next one.

## 5. DOM structure

```bash
webview_find_element(selector: "div[onclick], span[onclick]")
webview_find_element(selector: "div > div > div > div > div > div", limit: 5)
webview_execute_js(script: "[...document.querySelectorAll('button, a, input, select, textarea')].filter(e => !e.closest('[data-testid]')).map(e => e.outerHTML.slice(0, 80))", readOnly: true)
```

- [ ] Buttons and links are `<button>` and `<a>`, not a `<div>` with a click handler. React attaches its handlers without an attribute, so the first search does not find those. In an `ai` snapshot they are `div` or `span` lines with a ref.
- [ ] Lists, tables and forms use their own elements.
- [ ] There are no wrappers without a purpose.
- [ ] Controls that tests use have a `data-testid`. The third call lists those without one.
- [ ] Empty lists and failed loads say so instead of showing nothing.

## 6. Event flow

Write down the events you expect, for example `data:saving`, `data:saved`, `ui:refresh`. Then record them, and those that must not come:

```bash
clear_logs(source: "events")
ipc_listen(action: "start", events: ["data:saving", "data:saved", "ui:refresh", "error:save"])
webview_interact(action: "click", selector: "@e8")
webview_wait_for(text: "Saved", timeout: 10000)
event_get_captured(limit: 20)
ipc_listen(action: "stop")
```

There are no wildcards: name each event.

- [ ] All expected events came once and in the right order.
- [ ] Their payloads are right.
- [ ] No error event came.

## 7. State

A store such as Zustand or Redux cannot be reached from outside unless the app offers it. In a development build add a line such as `window.__store = useOrderStore`, then read it before and after the action:

```bash
webview_execute_js(script: "window.__store.getState()", readOnly: true)
webview_interact(action: "click", selector: "@e5")
webview_execute_js(script: "window.__store.getState()", readOnly: true)
```

- [ ] Only the expected fields changed.
- [ ] After a failed command the state is as before, or shows the error.

## 8. Error handling

An error boundary catches errors that happen while React renders. An error in an event handler or in asynchronous code does not reach it. To test one, let a component fail in a development build:

```tsx
if ((window as any).__failIn === 'OrderTable') throw new Error('test');   // first line of OrderTable
```

```bash
webview_execute_js(script: "window.__failIn = 'OrderTable'; true")
webview_interact(action: "click", selector: "@e5")                   # anything that renders the table again
webview_dom_snapshot()
read_logs(level: "error", lines: 10)
```

- [ ] The rest of the app still works.
- [ ] The user sees a message that helps, not a stack trace, and can try again.

Test failing commands too: call the feature while the backend refuses, and look at what the user sees.

## 9. Speed

```bash
webview_execute_js(script: "({nodes: document.querySelectorAll('*').length, html: document.body.innerHTML.length})", readOnly: true)
webview_execute_js(script: "performance.getEntriesByType('navigation').map(n => ({interactive: Math.round(n.domInteractive), loaded: Math.round(n.loadEventEnd)}))", readOnly: true)
```

Compare the numbers before and after the change. For slow commands see [the debug playbook](debug-playbook.md#4-an-ipc-call-is-slow), for growing memory [its recipe](debug-playbook.md#8-the-app-gets-slower-over-time).

## 10. Repeat a critical flow

Write each important flow (create, edit, delete, log in) once as a [workflow](mcp-tools.md#workflow-tools) and run it before and after a change:

```bash
tauri-connector workflow run flows/create-order.json --wait-ms 30000
tauri-connector workflow get <runId> --include steps,evidence
```

- Find elements by `role` with `name`, `label` or `testId`, inside the dialog or panel (`scope`). Use `css` only if nothing else works.
- Give every step that changes something an `expect`, and the whole spec a `goal`, such as the new row in the table.
- Use a new `runKey` for each run, for example `create-order-<commit>-1`. With an old key you get the old run back.

- [ ] Both runs end with `status: completed` and `goalStatus: passed` (exit code 0).
- [ ] The data in `steps[].outcome.data` is the same.

If the second run fails, `blockedStep` and `blockedOutcome.error.code` name the difference: `target_not_found` (the control was renamed or removed), `not_actionable` (it is disabled now), `condition_timeout` or `postcondition_failed` (the expected state did not come). A passed goal shows what the page displays; if the change is about storing data, check the data too.
