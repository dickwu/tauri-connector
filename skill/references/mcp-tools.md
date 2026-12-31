# MCP Tools Reference

Every MCP tool with its parameters, defaults and results. The server inside the app and the standalone server (`tauri-connector-mcp`) offer the same tools with the same defaults. The standalone one adds [`driver_session`](#driver_session). To set either one up, see [SETUP.md](../SETUP.md), Step 6.

- [Conventions](#conventions) and [calls that run at the same time](#calls-that-run-at-the-same-time)
- [Reading the page](#reading-the-page): snapshot, search, find, styles, JavaScript
- [Acting on the page](#acting-on-the-page): interact, keyboard, locator, wait, act and verify
- [Screenshots and artifacts](#screenshots-and-artifacts)
- [Element picker](#element-picker)
- [Windows](#windows)
- [IPC and events](#ipc-and-events)
- [Logs and marks](#logs-and-marks)
- [App identity, health and IPC capture sessions](#app-identity-health-and-ipc-capture-sessions)
- [Workflow tools](#workflow-tools)
- [Batch](#batch)
- [Status and setup](#status-and-setup)

## Conventions

- **Arguments** are camelCase; snake_case works too (`window_id`). An unknown argument, a wrong type or a value out of range fails with `invalid_arguments`. The message lists the valid names, and nothing ran.
- **`windowId`** exists on every tool that works on a page. The default is `main`. The tables leave it out unless it means something else. In an app that has only one window, with another name, most tools take that one. The element picker, workflows, `ipc_capture`, `runtime_health` and screenshots with a *Token* parameter need the name.
- **`selector`** is a CSS selector or an `@eN` ref of that window, unless the table says otherwise.
- **`authToken`** is the app's workflow token ([SETUP.md](../SETUP.md), Step 6b). Tools marked with *token* need it as soon as the app has one. Give it to the server inside the app as an argument. The standalone server adds it from `TAURI_CONNECTOR_WORKFLOW_TOKEN`.

**Results.** A result has one text block with compact JSON. An object is also in `structuredContent`, unless the result has an image: some clients then show the model nothing but `structuredContent`. The text block always has all of the data. The top-level `outcome` holds `execution`, `effect`, `verification` and timing. Images are separate image blocks. If one is left out, `imageOmissionReason` says why: `image_too_large` (over 3 MiB: ask for a smaller `maxWidth` or `maxBytes`, or open the file at `path`), `redaction_not_verified`, `image_unavailable` or `unsupported_image_type`.

**Protocol versions.** Both servers speak MCP 2026-07-28, 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05. The last two have no `structuredContent`: there the text block has the data.

**Errors.** A failed call has `isError: true`, the text in `structuredContent.error`, and `structuredContent.outcome` with `error.code` and, if there is any, diagnostic `data`. The `workflow_*` tools, the element picker, `app_identity`, `runtime_health`, `ipc_capture` and `ipc_query` put `code`, `stage` and `message` directly into `structuredContent`. What each code means and what to do next: [troubleshooting.md](troubleshooting.md#error-codes).

### Calls that run at the same time

You can send several calls at once. The app orders the ones that would disturb each other:

| Calls | While they run |
|---|---|
| `webview_dom_snapshot`, `webview_search_snapshot`, `webview_find_element`, `webview_get_styles`, `webview_screenshot`, `debug_snapshot`, `webview_execute_js` with `readOnly: true` | Share the window with each other; only snapshots and searches take turns. They also work in a quarantined window |
| `webview_interact`, `webview_keyboard`, `webview_act_and_verify`, `webview_locator` with an action other than `text`, `manage_window` with `resize`, `ipc_monitor`, an open element picker | Have the window for themselves. Other windows are not affected |
| `ipc_execute_command`, `ipc_emit_event` | One at a time in the app |
| `webview_execute_js` without `readOnly`, `ipc_capture` with `start` | Have the window for themselves, and count as an IPC call too |
| A running workflow | Has all windows and IPC for itself |
| `webview_wait_for`, `webview_locator` that only reads, logs, captured IPC and events, `ipc_listen`, marks, artifacts, `manage_window` with `list`, `info` or `focus`, `resources`, status tools | Never wait |

A call that has to wait does so for up to 15 s. Calls that wait for the same window get it in the order they came. A later one can go first only while an earlier one also waits for something else, such as a running IPC command. Once everything that came before the earlier one has finished, only reads can still go first, so calls in a loop cannot keep it waiting. After 15 s a call fails with `resource_busy`, which names the holder; nothing ran. If the client disconnects or cancels the call (`notifications/cancelled`), a call that still waits is dropped, and a batch ends before its next action. What already runs finishes. Only the standalone server cannot take back a single call that it has passed to the app.

## Reading the page

### webview_dom_snapshot

Returns the page as a text tree. In `ai` mode, elements that you can act on have a ref such as `ref=e5`; other tools accept it as `@e5`. The row of a field without an ARIA role says what it is, for example `input [ref=e7, type=date]` or `div [ref=e8, contenteditable]`. A plugin up to 0.17.12 gives such fields, also password, colour and file fields, no ref: use a CSS selector there, such as `input[type=password]`.

| Param | Type | Default | Description |
|---|---|---|---|
| `mode` | string | `ai` | `ai`: refs, React component names, portals, virtual lists, but no [plain text](snapshot-budget.md#plain-text) such as paragraphs and messages. `accessibility`: roles, names and plain text, no refs. `structure`: tag, id, classes and `data-testid`, no text |
| `selector` | string | | CSS selector of the part to show. No match is an error (`target_not_found`) |
| `maxTokens` | integer | 4000 | Budget for the text in the result. Larger parts go to files. `0`: every row in the result |
| `noSplit` | boolean | false | Same as `maxTokens: 0` |
| `includeRefs` | boolean | false | Also return the table of all refs with role, name and selectors. You do not need it to act on refs |
| `maxDepth`, `maxElements` | integer | 0 | Limits of the walk through the page. `0`: no limit but the time |
| `timeBudgetMs` | integer | 1000 | Time for the walk, at most 10000 |
| `reactEnrich` | boolean | true | React component names: `component=` on the first element that a component renders |
| `followPortals` | boolean | true | Show portals (`aria-controls`, `aria-owns`) under their trigger |
| `shadowDom` | boolean | false | Walk into shadow DOM |

```jsonc
{
  "snapshot": "<text tree>",
  "meta": {
    "elementCount": 812,
    "refCount": 96,
    "inlineComplete": false,       // true: nothing was split, folded or cut off
    "split": true,                 // parts of the page are in files
    "snapshotId": "<uuid>",
    "subtreeFiles": [
      { "name": "subtree-0.txt", "label": "main>ul", "path": "<absolute path>", "estimatedTokens": 3200 }
    ],
    "allRefsPath": "<log_dir>/snapshots/<uuid>/refs.json",
    "collapsedCount": 0,           // similar rows folded out of the text
    "truncatedReason": null,       // "maxElements", "maxDepth" or "time": the walk stopped early
    "overlays": []                 // open modals and floating windows
  }
}
```

**Refs.** An element keeps its ref as long as it does not change: the same node with the same role, name and identifying attributes such as `id` or `data-testid`. A new or changed element gets the next number, and a window never uses a number twice while the app runs, also not after a reload or after it was closed and opened again. So every ref you were given still works, or the call fails with `stale_ref`, or with `ref_not_cached` if its window was closed or more than 20,000 other refs were shown since. It never means another element. This holds for all tools that return refs: snapshots, searches, `webview_find_element`, `get_cached_dom`, `debug_snapshot` and `webview_act_and_verify`. After a restart of the app the numbers start again, so take a new snapshot. With a plugin up to 0.17.12 each snapshot counts from `e0` again, so use only the refs of the last one.

A virtual list may reuse its rows while it scrolls. A button "Delete" keeps its ref then, but it may sit in another row. So take a new snapshot after scrolling such a list, and read the ref from there.

Files, folded rows and overlays are explained in [snapshot-budget.md](snapshot-budget.md).

### webview_search_snapshot

Searches the text tree of the whole page, including rows that a snapshot folded or put into files. For a message or any other text of the page use [`webview_find_element`](#webview_find_element): the tree of mode `ai` has no [plain text](snapshot-budget.md#plain-text).

| Param | Type | Default | Description |
|---|---|---|---|
| `pattern` | string | required | Regular expression, matched line by line. Start it with `(?i)` to ignore case |
| `context` | integer | 2 | Lines around each match, at most 10 |
| `mode` | string | `ai` | Snapshot mode, as above |
| `fresh` | boolean | false | Always read the page again |

It reuses a snapshot that is less than 10 s old if neither a tool nor the page itself has changed anything since. A few changes can go unnoticed, such as a checkbox that the app's own code ticks: pass `fresh: true` if that matters. What a snapshot [never shows](snapshot-budget.md#what-the-text-leaves-out), a search does not find either. Returns `matches[]` (`line`, `content`, `context`), `total`, `cached` and `ageMs`. Without a match, `hint` says which texts the mode misses. With `truncated: true` there were more matches than fit into one answer. `snapshotTruncated` means that the page was too large to read completely, so a missing match proves nothing.

### get_cached_dom

Returns the page's plain text and its last snapshot from the app's memory. The page is read again if the copy is 10 s old, or if a tool or the page itself has changed something since. As in a search, a few changes can go unnoticed until then. If the page cannot be read, you get the old copy with a `warning`. Use `webview_dom_snapshot` to choose what to act on.

| Param | Type | Default | Description |
|---|---|---|---|
| `maxChars` | integer | 20000 | Longest text per field. `snapshot` ends after a whole row |
| `includeHtml` | boolean | false | Also return the page's HTML |

The result has `text_content`, `snapshot`, `snapshot_mode`, `text_age_ms`, `snapshot_age_ms`, `lengths` (full lengths), `truncated` and `cached`.

### webview_find_element

| Param | Type | Default | Description |
|---|---|---|---|
| `selector` | string | required | What to look for: a CSS selector, an XPath, a text or a regular expression |
| `strategy` | string | `css` | `css`, `xpath`, `text` (part of the element's text, with case), `regex` (ignores case) |
| `target` | string | `text` | What `regex` looks at: `text`, `class`, `id`, `attr` (all attributes as `name=value`), `all` (the HTML) |
| `limit` | integer | 20 | Most elements to return, up to 1000 |

This is the tool for a message or any other text of the page. It reads the whole text of an element, also across inner tags, but not what is in iframes, shadow roots and the values of fields. Hidden elements count too, with `visible: false`.

A text matches all ancestors too, so for `text`, and for `regex` on `text` or `all`, only the innermost elements are returned. Returns `elements[]` (`ref`, `tag`, `id`, `className`, `text`, `rect`, `visible`), `count` (all matches) and `truncated`. Use a `ref` such as `e12` as `@e12`.

### webview_get_styles

Computed styles of one element: `selector` (required) and `properties`, a list of names. Without `properties` you get all of them, which is several hundred lines.

### webview_get_pointed_element

The element that the user marked last with Alt+Shift+Click in the app: tag, id, classes, text, position and attributes. Reading it also clears it; without one the call fails with `target_not_found`. The app does not get this click if a connector command ran in the last 5 minutes; otherwise it does. For a guided selection use the [element picker](#element-picker).

### webview_execute_js

Runs JavaScript in the page and returns the result as JSON. The script can be

- an expression: `document.title`
- statements, where the last expression is the result: `const rows = document.querySelectorAll('tr'); rows.length`
- the body of an async function: `const r = await fetch('/x'); return r.status`

Expressions are tried first. `let` and `const` belong to one call, so a script can run again. A body without `return` gives its last top-level expression; if the page's Content-Security-Policy forbids `unsafe-eval`, write the `return`.

| Param | Type | Default | Description |
|---|---|---|---|
| `script` | string | required | Must not be empty |
| `timeoutMs` | integer | 30000 | Deadline in the page, 1 to 600000 |
| `readOnly` | boolean | false | You state that the script only reads. It then runs beside other reads, also in a quarantined window, and never causes a quarantine |

| Result | When |
|---|---|
| `execution_failed` | The script threw or rejected. `effect` is `none` if the page saw no IPC call, no writing request (`fetch` or XHR other than GET, HEAD, OPTIONS), no `sendBeacon` and no WebSocket send while it ran, else `possible` |
| `execution_timeout` | A promise was still pending at the deadline and the page saw none of those. The promise may still finish later. If the page got to the script only after its time was up, which can happen in a hidden window, the script did not run: the message says so, and you can send it again |
| `outcome_unknown` | The deadline passed after the page saw such a call, or the page never answered (blocked main thread, suspended WebView). The window and all IPC calls are quarantined, so scripts without `readOnly` are refused in other windows too. If the page answers after all, the quarantine ends by itself |
| `ipc_not_allowed` | Tauri's permission check refused an IPC call. That command did not run, but the statements before it did, so `effect` is `possible`. The window is not quarantined |

The page cannot see what a script starts for later (timers, event handlers) or what happens inside iframes. IPC that the app itself sends meanwhile counts as seen.

## Acting on the page

### webview_interact

| Param | Type | Default | Description |
|---|---|---|---|
| `action` | string | required | `click`, `double-click`, `hover`, `hover-off`, `focus`, `scroll`, `scroll-into-view`, `check`, `uncheck`, `select`, `drag` |
| `selector` | string | | The element. With `strategy`, also an XPath or a text |
| `strategy` | string | `css` | `css`, `xpath`, `text` |
| `x`, `y` | number | | A point in the viewport instead of `selector` |
| `value` | string | | For `select`: the option's value, or its label |
| `direction` | string | `down` | For `scroll`: `up`, `down`, `left`, `right` |
| `distance` | number | 300 | For `scroll`, in CSS pixels |
| `targetSelector` | string | | For `drag`: where it ends. Or `targetX` and `targetY` |
| `steps` | integer | 10 | For `drag`: number of move events |
| `durationMs` | integer | 300 | For `drag`: total time |
| `dragStrategy` | string | `auto` | For `drag`: `pointer` (pointer and mouse events) or `html5dnd` (HTML5 drag events). `auto` chooses `html5dnd` if the element or one around it is `draggable`. [Which library needs which](debug-playbook.md#7-drag-and-drop-does-not-work) |

- If several elements match, the first visible one is used, and the result has `matchCount` and a warning.
- `click`, `double-click` and `hover` send the full sequence of pointer and mouse events to the centre of the element, after scrolling it into view if necessary. An element that is invisible, cannot be scrolled into view or, for a click, is disabled, is refused with `not_actionable` and a `reason`. If another element covers it, the events still go to the target, and the result has `mismatch: true`, `hit` (the covering element) and a `warning`.
- The page can react between the events, as with a real mouse. If it renders the element anew when the pointer reaches it, the new one is clicked. If it removes or disables the element before the press, or renders it anew during the press, the call fails with `target_changed`: try again. If the press itself removes or disables the element, as in some menus, no `click` event follows, and `note` says so.
- `hover` runs JavaScript handlers. CSS `:hover` styles do not apply, because the real mouse does not move.
- `check` and `uncheck` work on checkboxes, radio buttons and switches, also on ARIA ones and through a label or wrapper. They click only if the state differs, and report `checked` and `changed`. If the click does not change the state, they fail with `postcondition_failed`. A partly checked box (`mixed`) can take two clicks. If the page may show another item in its place after the first click, they stop with the same error: take a new snapshot and try again. If the page shows the item in another place after the click, for example in a list of finished items, the state is read there. If the control is gone, the result has its last state and a `note`, or the call fails with `target_changed` if that was not the wanted state. A radio button cannot be unchecked: check another one of its group. If neither the control nor its label can be seen, a `warning` says that a user could not have changed it.
- `select` works on `<select>` only; an option that does not exist fails and lists the existing ones. If the app puts the old choice back at once, the call fails with `postcondition_failed`. A list that the page renders anew is treated as for `check`. Open any other kind of list with `click` and then click the option.
- `scroll` moves the element or its nearest scrollable ancestor; without `selector` the container in the middle of the window, else the one with the focus, else the page. If that one is already at its end, the next scrollable container around it moves instead, or the page. In the result, `scroll.container` is what moved and `scroll.scrolledBy` how far. `{x: 0, y: 0}` means that nothing could move further.
- `drag` with `html5dnd` reports `dropped`. If the element at the end point does not accept the drag, it fails with `postcondition_failed`. The message says why: no `dragover` handler called `preventDefault`, or `dropEffect` and `effectAllowed` do not fit. A list that sorts itself during the drag may have changed even so.
- The `text` strategy picks the deepest element that contains the text, visible ones first.

### webview_keyboard

| Param | Type | Default | Description |
|---|---|---|---|
| `action` | string | required | `fill` replaces the value of a field, `type` types at the caret, `press` presses a key |
| `selector` | string | | Is focused first. Required for `fill`. Without it `type` and `press` go to the focused element |
| `text` | string | | For `fill` and `type` |
| `key` | string | `Enter` | For `press`: a character, a named key (`Enter`, `Tab`, `Escape`, `Backspace`, `Delete`, `Space`, `ArrowDown`, `Home`, `End`, `PageUp`, `PageDown`, `Insert`, `F1` to `F24`) or a combination such as `Meta+z` or `Control+Shift+Z` |
| `modifiers` | string[] | | `ctrl`, `shift`, `alt`, `meta` |

- The selector must match one element, or have exactly one visible match. Otherwise nothing is typed (`ambiguous_target`). A wrapper with one field in it, as component libraries make them, stands for that field.
- `fill` updates React's controlled inputs. It also sets a `<select>` (value or label) and date, time, colour and range fields. An empty text clears the field. A value the field cannot hold fails with `invalid_arguments`, which names the expected form, such as `YYYY-MM-DD`.
- `type` puts the text at the caret, or over the selection. A field that does not have the focus gets it at the end, unless the user or the app has placed a caret there. If all text of the field is selected, which happens when the app focuses a field that has a value, `type` replaces it. To replace a value on purpose, use `fill`. A line break in the text presses `Enter` in a one-line field.
- `fill` and `type` keep to the field's `maxlength`, and a `warning` says how many characters did not fit. If the page moves the focus while you type, as code inputs with one box per digit do, the rest does not follow it, and a `warning` says so: type into each field by itself.
- `fill` and `type` also work in `contenteditable` elements, and `type` in Monaco. For Monaco use the `.monaco-editor` container, its hidden input ("Editor content") or a wrapper with exactly one editor. The result names `editor` and `method`; `verified: true` means that the text was read back. `fill` on Monaco fails with `not_actionable`.
- A call has 10 s. If typing a long text takes longer, it stops with `execution_timeout`, and the message says how many characters were typed. Type the rest with another call.
- `press` sends the events of a real key, with `key`, `code`, `keyCode` and `which`. If the page does not prevent it, the usual effect follows, and `defaultAction` names it (`null`: nothing followed). `Enter` submits the form of a field (`submit`), clicks the focused button or link (`click`), or breaks the line in a text area or editor. `Space` clicks a button, checkbox or radio button. In an editable field, `Backspace`, `Delete`, undo, redo and select all work too.
- If the browser does not submit the form because a field is invalid, `warning` names the field and the reason. Other keys send only their events: a letter writes no text, and `Tab` does not move the focus. An unknown key fails with `invalid_key`.

### webview_locator

Finds elements by meaning instead of position, and can act on the match.

| Param | Type | Description |
|---|---|---|
| `role` | string | ARIA role, also an implicit one: `button`, `textbox`, `link` |
| `name` | string | Accessible name. Alone it searches all exposed elements. If another filter, such as `role`, finds elements but none of them has this name, the error lists the names that they have (`candidates`) |
| `text`, `label`, `placeholder`, `alt`, `title` | string | Visible text, label of a form control, or that attribute |
| `testId` | string | `data-testid`, `data-test-id`, `data-test` or `testid` |
| `exact` | boolean | Compare the whole text with case. Default: part of it, ignoring case |
| `first`, `last`, `nth` | boolean, boolean, integer | Choose one of several matches; `nth` counts from 0 |
| `action` | string | `click`, `double-click`, `hover`, `focus`, `fill`, `type`, `select`, `check`, `uncheck`, `scroll-into-view`, or `text` to read the text |
| `value` | string | Required for `fill`, `type` and `select`. For `select`: the option's value, or its label |

All conditions must hold for the same element. An action on several matches without `first`, `last` or `nth` fails with `ambiguous_target`. Unlike `webview_interact`, a click on a covered element is refused, with `not_actionable` and a `reason`.

### webview_wait_for

Waits until all given conditions hold at the same time. Give at least one.

| Param | Type | Default | Description |
|---|---|---|---|
| `selector` | string | | Element to wait for, with `strategy` `css`, `xpath` or `text` |
| `state` | string | `attached` | State of `selector`: `attached`, `detached`, `visible`, `hidden`, `enabled`, `editable` |
| `text` | string | | Text on the page. Whitespace is normalised. Hidden text, values of inputs and same-origin iframes count too. If the text must be visible, use `selector` with `strategy: "text"` and `state: "visible"` instead |
| `url` | string | | Glob for the whole `location.href`, for example `**/settings*` |
| `loadState` | string | | `domcontentloaded` or `load`. `networkidle` is refused, because the connector does not count requests: wait for what they bring |
| `fn` | string | | JavaScript that becomes truthy. Promises are awaited |
| `timeout` | integer | 5000 | Milliseconds |

The result is `{found: true, elapsed_ms, lastObservation}`. When the time is up, the call fails with `condition_timeout`, and `outcome.data.lastObservation` shows the last state. A condition that throws, or a page that goes away, fails with `observation_failed`. To wait until something is gone, use `state: "hidden"` or `state: "detached"`. If the page's CSP forbids `eval`, an `fn` with several statements needs an explicit `return`; without it the call times out, with a warning that says so. A wait with `fn` reports `effect: possible`, because the function can change the page. Every other wait reports `none`.

### webview_act_and_verify

Acts, waits for a condition, and collects what was logged since the action.

| Param | Type | Default | Description |
|---|---|---|---|
| `action` | string | required | `click`, `fill`, `type`, `press`, `hover`, `drag` |
| `selector`, `text`, `key`, `targetSelector` | string | | As for `webview_interact` and `webview_keyboard` |
| `waitForSelector`, `waitForText` | string | | The expected state |
| `timeout` | integer | 5000 | For the wait |
| `includeLogs`, `includeRuntime` | boolean | true | Console errors and warnings, runtime failures |
| `includeIpc`, `verifyDom`, `verifyScreenshot` | boolean | false | IPC calls, a snapshot, a screenshot, saved as JPEG |

`verdict` is `passed`, `failed` (the action failed, or what you waited for did not come) or `inconclusive` (no condition was given, or it could not be checked). The result also has `actionResult`, `waitResult`, the logs and the DOM in `snapshot`, the `screenshot`, and `suggestions`.

A condition that nobody can check, such as an invalid selector or an unknown ref, is refused at the start, and the action does not run. If the action fails, the call fails with its error. If the wait fails, the error is `postcondition_failed` (what you waited for did not come) or `observation_failed` (it could not be checked). All of the above is then in `outcome.data`.

## Screenshots and artifacts

### webview_screenshot

A picture of the visible page, the window, or one element. *Token* for `source`, `target`, `includeImage`, `bringToFront` and `timeoutMs`.

| Param | Type | Default | Description |
|---|---|---|---|
| `selector` | string | | Capture one element: CSS selector or `@eN`. Of several matches it takes the first visible one, with the warning `multiple_matches` |
| `target` | object | | Instead of `selector`: a strict locator as in [workflows](#workflow-tools), for example `{"by": "role", "value": "dialog", "name": "Settings"}`. Several matches are an error (`ambiguous_target`) |
| `source` | string | `auto` | See below |
| `format` | string | | `png`, `jpeg`, `webp`. Without it: `jpeg`; with one of the *Token* parameters `png`, or `jpeg` if the PNG is larger than `maxBytes`. Only JPEG loses detail, and it shows transparent areas as white |
| `quality` | integer | 80 | 1 to 100, for JPEG only. WebP is always lossless, so it gives the warning `quality_ignored` |
| `maxWidth` | integer | | In pixels. The aspect ratio is kept |
| `maxBytes` | integer | 3145728 | Largest image, in bytes. See *Size* below. An image over the default is left out of the answer (`image_too_large`), so raise this only together with `save` |
| `annotate` | boolean | false | Draw a label `[N]` on each element in the picture whose ref `@eN` is from the last `ai` snapshot of the whole page, or from a later read such as a search. Without such refs it takes an `ai` snapshot first |
| `bringToFront` | boolean | false | Unminimize, show and focus the window first |
| `includeImage` | boolean | true | `false`: return only the metadata |
| `save` | boolean | false | Also save the image as an artifact. `nameHint` becomes part of its file name, `outputDir` is its directory |
| `timeoutMs` | integer | 10000 | At most 30000 |

| `source` | What you get |
|---|---|
| `webview_native` | The WebView's own picture of the page, without the title bar and without windows in front. It needs no Screen Recording permission. Effects of the window system, such as `backdrop-filter` blur, are missing |
| `window_native` | The page as the window system shows it, with effects such as blur, but without the title bar. On macOS this needs the Screen Recording permission, and a playing `video` can be missing. Not available on Windows, nor for native Wayland windows on Linux |
| `dom_rendering` | Drawn from the DOM. The only one that also shows the part of an element that is outside the window or scrolled out of its container. Needs `window.snapdom` ([SETUP.md](../SETUP.md), Step 5) |
| `auto` | The first of these that works, in this order. For an element that the window does not show completely `dom_rendering` comes first, if the app has snapdom |

A source that you name is never replaced by another one. `captureSource` says what was used, and `fallbacks` what failed before it. If `webview_native` gives a whole page of a single colour, `auto` also tries `window_native`. `fallback.outcome` then says which picture you got: with `used` the second one, with `also_uniform` or `failed` the first one. Pictures from different sources differ, so compare only pictures from the same one.

- **Size.** A picture has at most 16,000,000 pixels and `maxBytes` bytes. One with too many pixels is scaled down. One with too many bytes becomes a JPEG, unless you named a `format`, and is then scaled down until it fits. The warnings `capture_reencoded` and `capture_downscaled` say so. `downscale.applied` says whether the captured region shrank from `originalPx` to `imagePx`. A requested reduction via `maxWidth` has reason `max_width` and needs no warning. Budget reasons are `capture_budget` for pixels and `byte_budget` for bytes. A format change alone leaves `applied` false. The report also includes `scale` and `convertedFrom`; `geometry.cssToImage` includes the scale. For full resolution capture a smaller window or one element.
- **Masks.** These are black in the picture: password fields; fields whose name, id or `autocomplete` looks like a secret; elements with `data-connector-sensitive` or `data-sensitive="true"`; regions that the app declares in `window.__CONNECTOR_SENSITIVE_REGIONS__`, an array of up to 256 `{x, y, width, height}` in CSS pixels; and what the connector cannot look into: frames of another origin, plugin content, and custom elements that have a closed shadow root and show no children of their own. The warning `regions_blacked_out` lists them. Everything else is shown, also a `canvas`, a `video` and other closed shadow roots, so mark those if their content is secret. A mask covers all that the element shows, also outside of its own box, and about 2 px around it. It stays at the element's place even if the element is scrolled out of its list or something lies over it, so other content there can be black too. If it moves during the capture, as in a marquee, a part of the element can be visible next to its mask; the warning `page_changed_during_capture` then says so. With `dom_rendering`, what a declared region covers is also left out of the drawing, and so is each text or image that it touches. If a table cell that spans several columns or rows is left out or marked, or a row that such a cell reaches into, all rows that belong together are left out. The warning `parts_left_out` lists those that the picture would have shown. The rest of the picture can be a few pixels off. Where you can, mark the elements with `data-connector-sensitive` instead of declaring a region: then only they are left out, apart from such table rows.
- **An element that the window does not show**, because it is outside the window or scrolled out of its container, fails with `not_actionable`, `reason: "outside_viewport"`, unless the app has snapdom: scroll it into view first. If the window shows a part of it, the rest is missing, with the warning `target_clipped`. What lies over the element, such as a dialog, is in the picture too, except with `dom_rendering`.
- **`dom_rendering` is not exact.** For example, if a sticky header or a block with a background colour has no padding and ends with a heading or paragraph that has a margin, snapdom 3.11.1 can draw everything below it too high, often by 15 to 45 px. A label there can be on the wrong element. Use `webview_native` for such pages.
- **A page that changes.** The plugin repeats the capture up to 3 times. If something still moves, you get the picture with the warning `page_changed_during_capture`. If the page still reloads, you get an error with `attempts`: try again when it is quiet. `consistency.viewportSettled: false` is no error: within 0.4 s the size of the page did not settle, or did not fit the window. Take another picture only if the page has just been reloaded.
- **A window that draws nothing**, because it is minimised, on another desktop or completely covered by other windows, fails with `window_not_visible`: use `bringToFront: true`. A locked Mac fails with `screen_locked`. The warning `page_hidden` means that the picture may be blank or old.
- **Plain pictures, in which nothing is blacked out.** If the page does not answer, keeps loading or reloading, or is completely covered by other windows, a call without `selector`, `annotate` or a *Token* parameter does not fail. It returns a plain picture of the window, and so do `debug_snapshot` and `webview_act_and_verify`. Such a picture has `pipeline: "legacy"`, the reason in `pipelineReason`, and the warning `legacy_renderer`. There is none if the window is minimised or on another desktop, nor on Windows and native Wayland: these calls fail then too.
- With `save`, `artifact` has the `path` and the id. `saveWarning` means that no file was written. `artifact.warning` with the code `artifact_not_listed` means that the file is there but not in the list of artifacts: use its path, not its id.
- With `annotate`, `annotations` says what each label is. `notAnnotated` lists the refs without one by the reason: `stale`; `notVisible`; `outsideImage`, in a picture of one element also what is around it or, with `dom_rendering`, over it; `covered` by something else, such as a dialog; `moved` during the capture, or drawn elsewhere by `dom_rendering`, as can happen to fixed and sticky parts and in lists with `column-reverse` (then use `webview_native`); `sameElement`, if it has the label of a newer ref. `snapshotId` names the latest snapshot, `refsPath` a file with these refs. The warning `labels_incomplete` means that the page was too large for the snapshot that `annotate` took itself: take one with a larger `timeBudgetMs` first.

### artifact_list, artifact_read, artifact_compare, artifact_prune

Saved screenshots are listed in `<app data>/<identifier>/.tauri-connector/artifacts/manifest.jsonl`. All running instances of the app share this list. Of several entries with the same id the newest counts.

Pictures of the element picker, and of `webview_screenshot` with one of its *Token* parameters, are also kept in the app's memory for five minutes. At most 128 pictures or 32 MiB are kept; the oldest ones go first. For their ids (`...:artifact:...`, `...:image`), and for every call with `authToken`, these tools use the memory instead of the saved files.

| Tool | Params |
|---|---|
| `artifact_list` | `kind` (for example `screenshot`), `limit` (100) |
| `artifact_read` | `artifact` (required): id or path. `includeImage` (true) |
| `artifact_compare` | `before`, `after` (required): ids or paths. `threshold` (0): largest share that may differ, 0 to 1 |
| `artifact_prune` | `keep` (50): newest entries to keep. `kind`: prune only this kind. `deleteFiles` (true): `false` only removes the entries |

`artifact_read` returns the entry (`artifact`), `path`, `mimeType`, `bytes`, and the picture. Of a text file it returns the first 64 KiB as `text`, with `truncated`.

`artifact_compare` compares pixel by pixel. It returns `pixelsDifferent`, `percentDifferent` (a share from 0 to 1) and `passed`, which is `percentDifferent <= threshold`. Pictures of different sizes never pass (`reason: "size_changed"`), nor does a JPEG against a PNG or WebP (`reason: "format_changed"`), because JPEG changes almost every pixel a little. So take both with the same `source`, `format` and window size, and if they are so large that they are scaled down, with the same smaller `maxWidth`. Files that are not pictures are compared byte by byte (`metric: "byte-diff"`). Comparing a file with itself is refused. A difference means that something changed, not that it is wrong: look at both pictures.

For pictures in the app's memory it only says whether the two are the same byte for byte (`equal`), and only if window, size, source and masks are the same (`comparable`). To compare pixels, save both with `save: true`. `artifact_prune` with `authToken` only removes pictures that have expired.

## Element picker

### webview_select_element

Lets the user point at an element in the app and confirm with a click or Enter. Escape or the cancel button ends it. While it is open, clicks do not reach the app. *Token.*

| Param | For | Default | Description |
|---|---|---|---|
| `action` | | | `start`, `get`, `cancel`. Without it: start and wait up to 10 s |
| `requestKey` | start | | 1 to 128 bytes. If the answer is lost, send the same key and options again and you get the same picker |
| `timeoutMs` | start | 60000 | How long the picker stays open, 5000 to 120000. Polling does not extend it |
| `waitMs` | start, get | 0 | Wait up to 10000 ms for the result |
| `pickerId` | get, cancel | | The id that `start` returned |
| `captureScreenshot` | start | true | Take a picture after the selection |
| `screenshotSource` | start | `auto` | As `source` of `webview_screenshot` |
| `includeImage` | start, get | false | Include that picture in the result |

```json
{"action":"start","requestKey":"pick-save-button","waitMs":0}
{"action":"get","pickerId":"<from start>","waitMs":10000,"includeImage":true}
```

- `status` is `created`, `installing`, `awaiting_selection`, `selected`, `cancelled`, `expired`, `target_changed` or `failed`. `screenshot.status`, `cleanup.status` and `resultComplete` are separate: an element stays selected even if its picture failed. Only `failed` and a refused call set `isError`. A picker that is still open, or that ended with `cancelled`, `expired` or `target_changed`, looks like a normal result: read `status`.
- The result has locator candidates that were unique when the user chose. Check them again before you act: a selection is an observation, not permission to click.
- The result is kept for five minutes after the picker ends. An app has at most four open pickers, and one per window.
- `cleanup.status: "unconfirmed"`: the page did not say that the picker is gone, so its window stays reserved for up to a minute. To free it now, cancel again, reload the page or use [`resources`](#resources).
- Elements inside iframes, canvas and shadow roots cannot be selected, only their host.
- If a container cuts the element off, as a scrolled list does, the picture ends there and `screenshot.geometry.clipped` is `true`.

## Windows

### manage_window

| Param | Type | Description |
|---|---|---|
| `action` | string | `list`, `info`, `focus`, `resize` (required) |
| `windowId` | string | For `info`, `focus` and `resize`. Default `main` |
| `width`, `height` | integer | For `resize`, in logical pixels. Both are required |

- `info` returns the size and position in physical pixels, and `logicalSize`, `physicalSize` and `scaleFactor`.
- `resize` returns the size the window has afterwards. If it is not the one you asked for, `resized` is `false`, `requested` has your size, and there is the warning `size_not_applied`.
- `focus` unminimizes, shows and focuses the window without using its page. It therefore works when page commands fail with `window_not_visible`. If the system does not give the window the focus, `focused` is `false`, with the warning `focus_not_acquired`. It cannot unlock a locked screen.

## IPC and events

### ipc_get_backend_state

App name, identifier and version, Tauri version, debug or release, OS, architecture, and the windows. No parameters.

### ipc_execute_command

Calls one of the app's Tauri commands, as `invoke()` in the page would.

| Param | Type | Default | Description |
|---|---|---|---|
| `command` | string | required | Name of the command |
| `args` | object | | Its arguments |
| `timeoutMs` | integer | 15000 | At most 600000 |

`windowId` is the window that makes the call. If the command returns binary data, you get only its length: `{"type": "binary", "byteLength": 3}`. If its Rust code returns an error, the call fails with `execution_failed` and `effect: possible`, because the command may have done part of its work. If Tauri does not know the command or does not allow it (`ipc_not_allowed`), or cannot read the arguments (`invalid_arguments`), the command did not run. If no answer comes in time, the outcome is unknown: check the app before you repeat it.

### ipc_monitor, ipc_get_captured

`ipc_monitor(action: "start" | "stop")` records the IPC calls of one window. Start it in each window you are interested in. The page must confirm: `applied` is true only then, otherwise the call fails with `observation_failed` and says why. Monitoring continues after a page reload. It also adds the calls that the page made while it loaded (at most 200, from its first minute), marked `startup: true`. The answer to `stop` says if calls may be missing: `droppedCalls`, `pageGaps`, a `reason`, or `drainConfirmed: false` if the page did not hand over everything in time.

`ipc_get_captured` returns `events[]`, one entry per call: `id`, `command`, `args`, `timestamp`, `status`, `duration_ms`, `error` and `window_id`. `status` is `started` while the call runs, then `succeeded` or `failed`; `observation_interrupted` means that the page went away or monitoring stopped first. Long arguments and errors are cut and marked, for example with `args_truncated` and `args_length`. Binary arguments show only their length. In an app with Tauri's isolation pattern the arguments are encrypted and cannot be shown (`{"type": "encrypted"}`). `monitors[]` says for each window whether its calls arrive; the page is asked each time. `applied: false` means that calls are being missed: `reason` and `message` say why, and it stays so until the next `start` or page load. `applied: null` means that nobody knows just now: the page did not answer, or it is new and has not been told to record yet. `droppedCalls` counts lost calls. `pageGaps` counts how often the window left a page since `start`, by a reload, a navigation or because it was closed. The last calls of such a page, or only their results, may be missing, because WebKit sends nothing for a page that is being left. Params: `pattern`, `filter`, `since`, `sinceMark` ([below](#filters)) and `limit` (100).

### ipc_listen, event_get_captured

`ipc_listen(action: "start", events: ["order-saved"])` records Tauri events, whether the page or Rust code emits them. The app itself listens, so recording survives page reloads and needs no permission. There are no wildcards: name each event. With `windowId` it records only what is emitted to that window or to all windows, until the window closes. It then misses events that Rust code emits only to `EventTarget::Window` or `EventTarget::Webview`; without `windowId` it records those too. `stop` ends everything, or only the `events` and the `windowId` that you name. The answer to both says what is recorded from now on: the names in `listening`, and each name with its `windowId` in `listeners` (`null` for the whole app).

`event_get_captured` returns `entries[]` with `event`, `payload` and `timestamp`, and `listening`: if the event you miss is not in it, nobody recorded it. A payload over 4096 characters is cut to a text and marked with `payload_truncated: true` and `payload_length`. Params: `event` (exact name), `pattern`, `since`, `sinceMark` and `limit` (100).

### ipc_emit_event

Emits a Tauri event to all windows: `eventName` (required) and `payload` (any JSON).

## Logs and marks

Console output and runtime failures are always recorded. IPC calls and events are recorded only after `ipc_monitor` and `ipc_listen`. Each source is a file with one JSON object per line in the app's log directory (`log_dir` in `.connector.json`). Of a long run it keeps the newest 4 to 8 MiB. Every run of the app starts with empty files. `read_log_file` with `previous: true` reads the last finished run that logged anything, and `file` names the file. Only runs of the same executable count, so not those of the app from another worktree. If there is none, `entries` is empty and `note` says so.

### Filters

- `pattern` is a regular expression and `filter` a substring that ignores case. Both look at the whole stored line, not only at the message or the command name. A quote inside a message is stored as `\"`. If you give both, `pattern` counts.
- `since` (milliseconds since 1970) and `sinceMark` (a `markId` from `debug_mark`) leave out earlier entries. If you give both, the later one counts. Marks are lost when the app restarts, and an unknown mark is an error.
- `level` is a list with commas: `error,warn`. The console has `error`, `warn`, `info`, `log` and `debug`. A name that does not exist is an error.
- You get the newest entries that match, oldest first. `truncated: true` means that older ones match too, `olderDropped: true` that the log was so long that its beginning is gone.
- `warnings` says if entries are missing for another reason. `entries_lost`: they could not be written, for example because the disk is full. `page_not_drained` (only `read_logs`): the page did not hand over its newest lines, because it is busy, hidden or loading. Read again in a moment.

| Tool | Reads | Params |
|---|---|---|
| `read_logs` | Console of one window, including lines the page has not sent yet | `lines` (50), `level`, `pattern`, `filter`, `sinceMark` |
| `runtime_get_captured` | Uncaught errors, rejected promises, navigation, and requests that did not succeed | `kind`, `level`, `pattern`, `since`, `sinceMark`, `limit` (100), `windowId` (default: all) |
| `read_log_file` | One source as it is stored, this run or the previous one. `ipc` has a line for the start and one for the end of a call, with the same `id` | `source` (required): `console`, `ipc`, `events`, `runtime`. `previous` (false), `lines` (100), `level` (console and runtime), `pattern`, `since`, `sinceMark` (not with `previous`), `windowId` (default: all) |
| `clear_logs` | Empties a source, with the console lines that the pages have not sent yet. If a window does not answer, the warning `page_not_drained` names it: lines from just before may still arrive | `source` (`all`): `console`, `ipc`, `events`, `runtime`, `all` |
| `runtime_clear` | Empties the runtime log | none |

`kind` is a list with commas: `window_error`, `unhandledrejection`, `network`, `navigation`, `resource_error`. `network` has level `error` for a request that failed or timed out, `warn` for a status of 400 or higher, and `info` for one that the app cancelled; successful requests leave no entry. Console messages look as in the devtools. Large objects are shortened, and one message has at most 16 KB.

### debug_mark

Remembers the current time under a `markId`: `label` (optional). Pass it as `sinceMark` later to see only what an action caused.

### debug_snapshot

One call that collects the state of the app.

| Param | Type | Default | Description |
|---|---|---|---|
| `includeDom`, `includeLogs`, `includeRuntime` | boolean | true | Snapshot, console errors and warnings, runtime failures |
| `includeScreenshot`, `includeIpc`, `includeEvents` | boolean | false | A screenshot, saved as JPEG (`screenshotNameHint`), IPC calls, events |
| `since`, `sinceMark` | | | As [above](#filters) |
| `maxTokens` | integer | 4000 | For the snapshot |

If a part fails, it has an `error` instead of its data, and the result has `isError: true`. The other parts are there all the same.

## App identity, health and IPC capture sessions

All four tools: *token*.

**`app_identity`** tells which app answers: app id, name and version, plugin version, project name and directory, Cargo package, PID. If the app has no token, the `initialize` result of the server inside the app says the same in `_meta["dev.tauri-connector/app"]`.

**`runtime_health`** checks the socket, the page's connection and the page script separately. It never reloads or repeats anything. Params: `depth` (`transport`, `bridge`, `runtime`; default `runtime`) and `timeoutMs` (100 to 10000, default 2000).

- `runtime_not_installed` is normal on a page where no inspection command ran yet. `runtime_starting` means that the page still loads; `retryAfterMs` says when to look again.
- `screenLocked` is `true` or `false`, or `null` where it cannot be known. On a locked Mac the page does not answer, but the app is alive.
- `checks.ipc` tells how the page sends its IPC calls, found out with a call that does nothing. `transport: "post_message"` means that Tauri's IPC protocol failed in this page. Calls are then slower, and `ipc_monitor` and `ipc_capture` do not see them. The usual cause is a Content Security Policy whose `connect-src` lacks `ipc: http://ipc.localhost`. Another one is a command that returns text that is not JSON with `tauri::ipc::Response`; Tauri then runs this command a second time.

**`ipc_capture`** starts a capture session that belongs to you. Other sessions, `ipc_monitor` and `clear_logs` do not affect it.

```json
{"action":"start","windowId":"main","options":{"resultPolicy":"preview","argumentPolicy":"metadata","followPages":false,"commands":["save_order"]}}
```

- `start` returns `captureSessionId`; `status` and `stop` need it. A session ends after ten minutes at the latest and can be read for 15 minutes more. At most eight run at the same time.
- With the policy `metadata` (default) a session records only which command was called, when, and how it ended. `preview` adds shortened and redacted content, but only for commands and fields that the app allows (`TAURI_CONNECTOR_CAPTURE_PREVIEW_COMMANDS`, `TAURI_CONNECTOR_CAPTURE_PREVIEW_PATHS`).
- Without `followPages` a page load ends the recording. With it, recording goes on in the new page and includes the calls it made while it loaded, marked `startup: true` (at most 200).
- `applied` in the status says whether the page's calls arrive now. `false` means that they are being missed; `reason` and `message` say why. `null` means that nobody knows just now: the page did not answer, or it is new and has not been told to record yet (`reason: "page_changed"`). The session goes on: ask again in a moment.

**`ipc_query`** reads a session: `captureSessionId` (required), `cursor` (the `nextCursor` of the previous answer, unchanged), `invocationId`, `phase` (`started`, `succeeded`, `failed`), `limit` (1 to 500, default 100), `maxBytes` (1024 to 65536, default 32768; less than 2048 counts as 2048).

- While `hasMore` is true, go on with `nextCursor`. An event that is too large for `maxBytes` comes without its content, marked `truncated: true`.
- Events are listed in the order in which they reached the app, so the end of a short call can come before its start. `invocationId` links the two.
- `pending[]` has the calls without an end, the oldest first, and `pendingCount` their number. They still run or were no longer observed.
- An empty answer does not prove that there was no IPC: look at `applied`, which means the same as in the status, `gap` and `droppedEvents`. A successful `invoke` does not prove that data was stored.

## Workflow tools

Send steps you already know as one spec. The app runs them, checks the conditions and never repeats an uncertain write. *Token*: always needed, except for `workflow_capabilities`.

| Tool | Arguments | Meaning |
|---|---|---|
| `workflow_capabilities` | `windowId` | What the app supports, its limits, and whether a token is configured (`authentication.configured`) |
| `workflow_run` | `spec`, `waitMs` (0 to 30000, default 1000) | Start a run, or get the run that already has this `runKey`. When `waitMs` is over, the run continues |
| `workflow_get` | `runId`, `cursor`, `include` (`steps`, `events`, `evidence`), `evidenceId`, `offset` | Read progress and evidence. Never acts |
| `workflow_cancel` | `runId` | Send no further steps. Nothing is undone |
| `workflow_resume` | `runId`, `expectedRevision`, `checkpointId`, `intent` | `continue` a paused step that was not sent, or `reconcile`: check again whether an uncertain step worked |

### Spec

```json
{
  "schemaVersion": 1,
  "runKey": "create-task-smoke-001",
  "inputs": { "title": "Test task" },
  "steps": [
    { "id": "open", "op": "click",
      "target": { "by": "role", "value": "button", "name": "New task" },
      "expect": { "kind": "element", "target": { "by": "role", "value": "dialog", "name": "New task" }, "state": "visible" } },
    { "id": "title", "op": "fill",
      "target": { "scope": { "by": "role", "value": "dialog", "name": "New task" }, "by": "label", "value": "Title" },
      "value": { "fromInput": { "key": "title" } } },
    { "id": "save", "op": "click",
      "target": { "scope": { "by": "role", "value": "dialog", "name": "New task" }, "by": "role", "value": "button", "name": "Save" },
      "expect": { "kind": "element",
        "target": { "by": "testId", "value": "task-row", "entity": { "attribute": "data-task-title", "value": { "fromInput": { "key": "title" } } } },
        "state": "visible" } },
    { "id": "read-id", "op": "query",
      "target": { "by": "testId", "value": "task-row", "entity": { "attribute": "data-task-title", "value": { "fromInput": { "key": "title" } } } },
      "query": { "kind": "attribute", "name": "data-task-id" } }
  ],
  "goal": { "kind": "result", "stepId": "read-id", "pointer": "/value", "operator": "nonEmptyString" }
}
```

| Field | Values |
|---|---|
| `schemaVersion` | `1` (required) |
| `runKey` | 1 to 1024 bytes (required). Names the run: the same key with the same spec gives you the run that exists, also after a restart of the app. The app forgets the oldest keys only after more than 10,000 runs |
| `steps` | 1 to 100 (required). Each has an `id` and an `op` |
| `goal` | A condition that is checked after the last step. Without it `goalStatus` is `not_requested` |
| `inputs` | An object that steps read with `fromInput` |
| `windowId`, `deadlineMs` | `main`; 60000, at most 300000 |
| `defaults` | `stepTimeoutMs` (10000), `locatorTimeoutMs` (3000), `pollIntervalMs` (100, at least 10), `failureEvidenceGraceMs` (2000, at most 2000) |
| `evidence` | `{"success": "summary", "failure": "scoped", "maxInlineBytes": 16384}`; 1024 to 65536 bytes |
| `mode`, `schedule` | Only `strict` and `sequential` |

**Steps.** `click(target)`, `fill(target, value)`, `type(target, value)`, `press(key, target?)`, `wait(condition)`, `query(target, query)`, and `tool(tool, args, bindings?)` for `bridge_status` and `ipc_get_backend_state`. A query is `{"kind": "value"}`, `{"kind": "text"}` or `{"kind": "attribute", "name": "data-id"}`. Its result is `{"value": ...}`. Every step can have `expect`, `timeoutMs` and `windowId`. If an expectation fails, later steps do not run. The `outcome.data` of a step that clicks or types has the `warning`, `note` and `defaultAction` that [`webview_interact`](#webview_interact) would give. Read them after a success too: a `warning` says, for example, that a `maxlength` cut the text. If typing a long text takes longer than the step may, it stops with `execution_timeout`, and the message says how far it got: give such a step a larger `timeoutMs`.

**Targets.** `{"by": "role" | "label" | "testId" | "css", "value": ...}` with optional `name`, `scope` (another target, at most 4 deep) and `entity` (`{"attribute": "data-id", "value": ...}`). Together they must match exactly one element. An action scrolls it into view and waits up to `locatorTimeoutMs` until it is visible, enabled and not covered. Otherwise the step fails with `not_actionable` and a `reason`, and nothing was sent. In a Monaco editor, `type` and `press` also accept the hidden input (label "Editor content") if the editor itself is visible; `fill` is refused. `@eN` refs do not work here.

**Values.** A string, number or boolean; `{"literal": <any JSON>}`; `{"fromInput": {"key": "title"}}`; or `{"fromStep": {"stepId": "read", "pointer": "/value"}}` with a JSON Pointer into the data of an earlier step.

**Conditions.**

| `kind` | Fields |
|---|---|
| `element` | `target`, `state`: `visible`, `hidden`, `attached`, `detached`, `enabled`, `editable` |
| `valueEquals`, `textContains` | `target`, `expected` |
| `attributeEquals` | `target`, `name`, `expected` |
| `result` | `stepId`, `pointer`, `operator`: `eq`, `exists`, `nonEmptyString`; `expected` |
| `all`, `any` | `conditions` (at most 100 in total, 8 deep) |

**Limits.** A spec has at most 256 KiB, a value at most 64 KiB. One workflow runs at a time, and up to 19 more wait for their turn; after that `workflow_run` fails with `resource_busy`. The time in the queue counts towards `deadlineMs`.

**Not possible.** Custom JavaScript, other IPC commands, parallel steps. A query on a password field, on anything marked with `data-connector-sensitive` or `data-sensitive="true"`, or on a field or attribute that looks like a credential fails with `capability_unavailable`.

### Report

`workflow_run`, `workflow_get`, `workflow_cancel` and `workflow_resume` return the same report:

| Field | Meaning |
|---|---|
| `status` | `queued`, `running`, `cancelling`, `paused`, `completed`, `failed`, `cancelled`, `interrupted` (the app restarted) |
| `reason` | An [error code](troubleshooting.md#error-codes) that explains `paused`, `failed` or `cancelled` |
| `goalStatus`, `originalTestVerdict` | `not_requested`, `passed`, `failed`, `inconclusive`. Reconciling never changes the original verdict |
| `goalError` | Why `goalStatus` is `failed`: `code`, `message` and sometimes `reason` |
| `allowedNextActions` | What is accepted next: `get`, `cancel`, `continue`, `reconcile` |
| `runId`, `revision`, `checkpointId`, `cursor` | `workflow_resume` needs the current `revision` as `expectedRevision`, and `checkpointId` |
| `steps[]`, `summary` | The outcome and data of each step; `completedSteps` and `remainingSteps` |
| `blockedStep`, `blockedOutcome` | The step that stopped the run |
| `mayHaveEffects`, `resourceIsolation` | Whether a write may have happened, and whether the app is still `quarantined` because of one with an unknown result |
| `persistenceWarning`, `warnings` | The state of the run could not be saved; what was moved out of a full or damaged history, and where to |
| `evidenceRefs[]`, `evidence`, `events` | Ids of stored evidence, and what you asked for with `include` |
| `coverage` | What was shortened (`truncated`, `omittedFields`) and what was not observed |

- `completed` alone is not success: read `goalStatus` and `originalTestVerdict` too. Over MCP only a failed, cancelled, expired or rejected run sets `isError`. A paused or unknown run looks like a normal result.
- The report hides what you sent. Every text and number from `inputs` and `args`, and from `value`, `expected` and `key` in steps, targets and conditions, appears as `[redacted]`, also inside longer texts. So a `query` that reads such a text back shows `[redacted]`. The same goes for every field whose name contains `password`, `token`, `secret`, `authorization`, `cookie` or `credential`. Conditions compare the real values: read `verification` of the step and `goalStatus`.
- If the answer to `workflow_run` is lost, send the identical spec again or read the run by `runId`.
- Read a piece of evidence with `workflow_get(runId: "...", evidenceId: "...", offset: 0)`. `evidencePage` has `content` (JSON text), `nextOffset` (pass it as the next `offset`; `null` at the end) and `totalBytes`.
- Failure evidence only describes the structure around the target: tags, roles, visible or enabled. It has no text or values, so add a `query` step for what you need.
- After a restart of the app, old runs can be read but not continued.

## Batch

### batch_actions

Runs a list of tool calls and returns one log. The CLI equivalent is `tauri-connector batch`.

| Param | Type | Default | Description |
|---|---|---|---|
| `actions` | array | required | See below |
| `mode` | string | `sequential` | `sequential`: one after the other. `parallel`: all at once, ordered only by `dependsOn` |
| `stopOnError` | boolean | true | Start nothing new after the first failure |
| `maxParallel` | integer | | How many actions may run at once |
| `timeoutMs` | integer | | Timeout for each action |
| `save` | string | | Also write the report to this file |

| Field of an action | Type | Description |
|---|---|---|
| `tool` | string | Any tool except `batch_actions`, `driver_session` and `workflow_*` |
| `args` | object | As in a direct call |
| `id`, `dependsOn` | string, string[] | Start only after these actions succeeded |
| `timeoutMs` | integer | For this action |
| `omitResult` | boolean | Keep only status and timing in the log |

```json
{ "mode": "parallel", "actions": [
  { "id": "open", "tool": "webview_interact", "args": { "action": "click", "selector": "@e5" } },
  { "id": "shown", "tool": "webview_wait_for", "args": { "selector": ".modal" }, "dependsOn": ["open"] },
  { "tool": "read_logs", "args": { "level": "error" }, "dependsOn": ["shown"] },
  { "tool": "webview_screenshot", "args": { "nameHint": "after-open" }, "dependsOn": ["shown"] }
] }
```

The report has `ok`, `mode`, `total`, `succeeded`, `failed`, `skipped`, `startedAt`, `durationMs` and `logs[]`. Each log entry has `tool`, `status` (`ok`, `error`, `skipped`), `startedAtMs` (from the start of the batch), `durationMs`, `result` or `error`, and `outcome`.

- An action fails when a direct call would fail, including a wait that times out and a `failed` verdict of `webview_act_and_verify`. Actions that depend on it are skipped. An `error` field in data that your own script or command returned does not count.
- With `stopOnError: false` the remaining actions still run, except those that depend on the failed one.
- An action that runs into its `timeoutMs` has an unknown outcome: it may still be running in the app.
- Screenshots are saved unless you set `save: false`, and the report then has their path instead of the image.
- If the report cannot be written to `save`, you still get it, with `persistenceWarning`. Do not repeat the actions.

## Status and setup

| Tool | Result |
|---|---|
| `bridge_status` | Connected pages (`clients[]` with `windowId`, `ageMs`, and `evalBlocked`: whether the page's Content Security Policy forbids `eval`), `pending` scripts, scripts that timed out but may still answer (`awaitingLateResult`), pages that tried to connect with a wrong key (`refusedHandshakes`, usually of another app on the same bridge port), and `fallbackAvailable`. Look here first when a window does not respond |
| `list_devices` | The running apps that this server can reach |
| `get_setup_instructions` | How to add the plugin to a project. Works without a running app |

### resources

Shows who uses which window, and ends a quarantine.

| Param | Type | Default | Description |
|---|---|---|---|
| `action` | string | `list` | `list` or `release` |
| `requestId` | string | | The quarantine to release |
| `all` | boolean | | Release every quarantine |

`list` returns `active[]` (`holder`, `resources`, `sinceMs`), `quarantined[]` (`id`, `requestId`, `reason`, `holder`, `resources`, `sinceMs`, `expiresInMs`), `quarantineTtlMs` and `lateSettlements[]`: what became of calls that had given up, each with `requestId`, `outcome`, `releasedQuarantine` and `atMs`. The `outcome` is `succeeded`, `failed` (it may have written something), `failed_without_effect`, `lost` (the answer will not come) or `expired` (the quarantine ended after its time). `release` only ends quarantines, never a running call. If a command crashed inside the plugin, its `requestId` is `null`: pass the `id` as `requestId`, or use `all`. What a quarantine means: [troubleshooting.md](troubleshooting.md#busy-windows-and-quarantines).

### driver_session

Only in the standalone server. It connects by itself, so you need this tool only to look at the connection or to change it. Once connected, the server stays with that app, also after a restart. Its calls never go to another app. While the app is not running, they fail with `app_not_found`. If the app runs but does not answer, because it is busy or a debugger has paused it, a call ends with `outcome_unknown` when its time is up, and may still run once the app goes on. If the server has to connect first, the call fails with `connection_failed`, and nothing was sent.

| Param | Type | Description |
|---|---|---|
| `action` | string | `status`, `start`, `stop` (required) |
| `host`, `port` | string, integer | Connect to this address instead of the app that was found |
| `appInstanceId` | string | Connect to this running app (from `list_devices`) |

`start` without an address connects to the same app again. If that app is gone, it takes the one that discovery finds. If it runs but does not answer, `start` fails with `connection_failed`; to use another app then, name it.

A client that uses MCP 2026-07-28 does not have this tool, because in that version no call prepares the next one. Instead, every tool that needs an app takes `appInstanceId` as an argument. Without it, the call goes to the app that discovery finds.
