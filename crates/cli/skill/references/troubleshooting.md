# Troubleshooting

Start with `tauri-connector doctor` in the project root. It checks the plugin, the capability, the ports, the running app and the MCP configuration, and prints a `Fix:` line for each problem. If the app runs but something looks wrong:

```bash
tauri-connector status           # which apps run, with project, PID, ports and state
tauri-connector bridge           # which windows have a connected page (MCP: bridge_status)
tauri-connector runtime-health   # socket, bridge and page checked separately (MCP: runtime_health)
tauri-connector resources        # what is running or quarantined (MCP: resources)
```

- [Read the outcome](#read-the-outcome)
- [Error codes](#error-codes)
- [Busy windows and quarantines](#busy-windows-and-quarantines)
- [Symptoms](#symptoms)

## Read the outcome

An error over MCP has `structuredContent.outcome`, and the text in `structuredContent.error` or `structuredContent.message`. An answer with a picture has the same fields in its text block only. The CLI prints the error and exits non-zero. The outcome separates three questions:

| Field | Values | Question |
|---|---|---|
| `execution` | `not_dispatched`, `completed`, `failed`, `outcome_unknown` | Did it run? |
| `effect` | `none`, `possible`, `confirmed` | May it have changed something? |
| `verification` | `not_requested`, `passed`, `failed`, `inconclusive` | Did the requested check hold? |

`error.code` is a stable code. Those that call for a certain next step are below; the message explains the others. `error.retryableBeforeDispatch: true` means nothing ran and the same call can be sent again.

- `not_dispatched`: nothing ran. Fix the cause and send it again.
- `failed` with `effect: none`: it failed and changed nothing. Send it again after fixing the cause.
- `failed` with `effect: possible`: the result is known, but part of the work may have happened. Check the app before you repeat it. An IPC command whose Rust code returned `Err` is reported this way.
- `outcome_unknown`: it was sent and no answer came back. Do not repeat it. Look at the app first.

## Error codes

### Nothing ran

| Code | Meaning and next step |
|---|---|
| `invalid_arguments` | The input was rejected: a missing, wrong or unknown argument, an invalid CSS selector or XPath, a script condition that does not parse, or a `sinceMark` that does not exist. Fix it and send it again |
| `invalid_key` | `press` does not know the key name |
| `ref_not_cached` | This `@eN` is not known for this window. It may be from another window, from one that was closed since, or from an earlier run of the app. Take a snapshot |
| `stale_ref` | The element behind the ref is gone or has changed. Take a new snapshot and choose the target again. The CLI never retries this with the old selector |
| `target_not_found`, `ambiguous_target` | The selector or locator matched nothing, or several elements where one is required. Narrow it with `name`, `scope`, `entity`, `nth` or a better selector |
| `not_actionable` | The element cannot be used. `reason` says why: `disabled`, `not_editable`, `not_visible`, `covered` by another element, or `outside_viewport` although it was scrolled |
| `resource_busy` | Another command has held the window for longer than the 15 s queue wait, or the window is quarantined. See [below](#busy-windows-and-quarantines). For a workflow it can also mean that all run slots are taken |
| `page_navigating`, `page_not_ready` | The page is loading, reloading, navigating or still empty, for example right after a script set `location` or submitted a form. Wait a moment and send it again. Scripts are never replayed on the new page. A page counts as ready when its HTML is parsed, even if images still load; route changes inside a page never cause this error |
| `bridge_not_connected` | No page of this window has connected yet: the app is starting or the dev server is compiling. Wait and retry. If the message counts refused handshakes, a page of another app uses the same bridge port: give each app its own `TAURI_CONNECTOR_BRIDGE_PORT` |
| `window_not_ready` | There is no window with this label: it does not exist yet, or it was closed. Check the label with `tauri-connector windows` |
| `origin_not_injected` | The window shows a page that the plugin does not run in. It runs in the app's own pages, at `build.devUrl`, and at the window URLs in the Tauri configuration. Waiting does not help: go back to a page of the app, or give the window that URL in the configuration |
| `window_not_visible` | The window is minimised, hidden or covered and its page does not answer. Run `manage_window(action: "focus")` or `tauri-connector windows focus`, or pass `bringToFront: true` (screenshots) or `--bring-to-front` (`eval`, `wait`, `screenshot`). `window_native` also gives this error if the window is on another desktop |
| `screen_locked` | macOS: the desktop is locked. Unlock it and retry. Focusing the window does not help. `status` and `runtime-health` report `screenLocked` |
| `ipc_not_allowed` | Tauri refused the command before its code ran: the window has no permission for it, or there is no command with this name. Add the permission to a capability, or check the name. Statements earlier in the same script did run |
| `unauthorized` | A workflow token is needed or does not match. See [Connecting](#connecting) |
| `capability_unavailable`, `protocol_mismatch` | The app's plugin is too old for this call, or a needed part is missing. The message says which. The actions `check`, `uncheck`, `select` and `scroll-into-view`, `scroll` without a target, and `double-click` with a locator need a plugin newer than 0.17.12 |
| `unsupported_feature`, `unsupported_condition` | Not supported at all, for example a parallel workflow schedule or an unknown operation |

### It ran

| Code | Meaning and next step |
|---|---|
| `condition_timeout` | A `wait` or an expected condition did not become true in time. `data` has the last observation. In a workflow, `error.reason` is the code of the last check if that check itself failed, for example `ambiguous_target`. If `blockedOutcome.execution` is `not_dispatched`, the time was over before the step was sent: nothing happened, and `continue` goes on if the run has time left |
| `execution_failed` | The action or script threw. Read `effect` to see whether something may have changed |
| `execution_timeout` | A script's promise was still pending at its deadline and no IPC or network write was seen. The promise may still finish later. For an action: the time ran out before all of it was sent, and nothing more follows. The message says how far it got, for example `after 12 of 40 characters`: type the rest with another call. If it says that nothing was sent or that the script did not run, try again |
| `csp_blocks_eval` | Your script itself uses `eval` or `new Function`, which the page's Content-Security-Policy forbids. Write it without them; the connector does not need them |
| `precondition_failed`, `postcondition_failed` | A state that was checked earlier no longer holds, or the expected result did not appear: the checkbox kept its state, the drop was not accepted. If the message says that the target may stand for another item now, take a new snapshot before you try again: the list may have given the element to the next item, and a second try could change that one |
| `target_changed` | The page replaced or removed the element during the action, for example when the pointer reached it, or after the first click of a double-click. Look at the page, then try again. If the message says that the click or the choice was sent, it may have worked. In a workflow: the window or page changed between two steps |
| `observation_failed` | The page could not report what was asked: a condition threw, the page went away, or its IPC calls cannot be seen. The message says why |
| `response_too_large` | The answer was over the message size limit. The connection stays open. Ask for less: a scoped snapshot, a smaller image, fewer rows |
| `outcome_unknown` | It was sent and the result was lost. Never replay it. Check the app, then see [below](#busy-windows-and-quarantines) |

### Workflows

| Code | Meaning and next step |
|---|---|
| `invalid_spec` | The spec was rejected before anything ran: unknown field, bad range, `waitMs` over 30000 |
| `semantic_budget_exceeded` | The page is too large to find the target: one search ends after 200,000 elements, 5 s, or the rest of the step's time. Use a CSS selector for the target or its `scope` |
| `semantic_version_changed` | The connector's script in the page was replaced between two steps. The step was not sent. If the run had already used that window, start it again with a new `runKey` |
| `binding_missing`, `binding_type_mismatch` | `fromInput` or `fromStep` found nothing, or a value of the wrong type |
| `run_key_conflict` | The same `runKey` was used with a different spec. To recover a lost submission send the identical spec. Use a new key only for new work |
| `run_not_found` | No run has this id. If the message names a copy of the journal, a very old run may be in there |
| `run_expired` | Only the report of this run is left, because newer runs took its place or the app restarted. Its evidence is gone and it cannot be continued. To run it again, use a new `runKey` |
| `stale_checkpoint` | Read the run again and use its current `revision` and `checkpointId` |
| `resume_not_safe` | The run is still executing, or there is nothing to reconcile |
| `app_instance_changed` | The app restarted. Runs from before the restart can only be read |
| `cancel_requested`, `cancelled_before_dispatch` | The run was cancelled, with or without a step already sent. For a single call or an action of a batch, `cancelled_before_dispatch` means that the client disconnected or cancelled it before it ran |
| `persistence_unavailable` | The app cannot store workflow runs. This is always so on Windows. Elsewhere the message names the file and the cause, such as a full disk or wrong access rights, and the next call tries again. Only `workflow_*` tools are affected |
| `capture_incomplete` | The step ran, but the app had no memory left to keep its result, so `data` is missing |

### Element picker and screenshots

| Code | Meaning and next step |
|---|---|
| `picker_gesture_in_progress` | A key or mouse button is still held down in the window. Release it and try again. Cancelling again ends a picker without waiting for it |
| `request_key_conflict` | That `requestKey` belongs to a picker with other options. Use a new key |
| `picker_limit_reached`, `picker_registry_full` | The app has four open pickers, or keeps 128 results. Finish or cancel one, or wait a few minutes |
| `input_isolation_unavailable` | The page cannot keep the user's click from the app, because the connector was not there when the page began to load. Reload the page |
| `cleanup_unconfirmed` | The page did not say that the picker is gone, so its window stays reserved for up to a minute. To free it now, cancel again, reload the page or release it ([Busy windows](#busy-windows-and-quarantines)) |
| `picker_gone` | Results are kept for five minutes. Start a new picker |
| `capture_backend_unavailable` | The chosen `source` cannot be used here. `dom_rendering` needs `window.snapdom` ([SETUP.md](../SETUP.md), Step 5) |
| `capture_not_ready`, `capture_context_changed`, `capture_timeout` | The page was not drawn yet, was replaced, or took too long. The connector tries again by itself while there is time. Taking a picture changes nothing, so you can repeat it |
| `capture_budget_exceeded` | No downscaling makes this capture fit: over 50,000,000 source pixels, an extreme aspect ratio, or a `maxBytes` that is too small. Capture a smaller window or one element |

### Finding the app (CLI and standalone MCP server)

| Code | Meaning and next step |
|---|---|
| `app_not_found` | No running app was found. The message lists where it looked |
| `connection_failed`, or `WebSocket connection failed` | Nothing was sent. Either nothing listens on the port, or the app runs but did not answer in time, because it is busy or a debugger has paused it. `tauri-connector status` then shows it as `unresponsive`: continue it if it is paused, and try again. Do not delete its `.connector.json`, and do not start the app a second time |
| `ambiguous_app`, `project_mismatch` | Several apps run, or the only one belongs to another project or another git worktree. See [Connecting](#connecting) |
| `stale_pid_file` | A `.connector.json` near the working directory names an app that no longer runs |
| `app_identity_mismatch` | The process behind the port is not the one this client selected |
| `app_identity_required` | `workflow cancel` or `workflow resume` with a run that this CLI did not start. Pass `--app-instance-id` with the `appInstanceId` from the report |

## Busy windows and quarantines

Commands that change a window take it for themselves; reads share it. Commands for different windows run in parallel. Scripts without `readOnly` and direct IPC calls run one at a time. The exact list is in [mcp-tools.md](mcp-tools.md#calls-that-run-at-the-same-time).

A command that finds its window taken waits up to 15 s, then fails with `resource_busy`. Nothing ran. The message names who holds it, and so do two lists in `outcome.data`, next to `waitedMs`, the time that the command waited:

- `holders`: running commands, each with `holder` (the tool), `resources` and `sinceMs` (its start, in milliseconds since 1970). `waiting: true` marks one that came first and is itself still in the queue. Wait for them, or find out why they take so long.
- `quarantines`: what is closed after an `outcome_unknown`, each with `requestId`, `reason`, `resources` and `expiresInMs`. New commands that need it for themselves are refused at once.

If a snapshot or a search says that `another read of window 'main' is still waiting for its page`, the page itself does not answer. `tauri-connector runtime-health` (MCP: `runtime_health`) shows how far a call gets.

Only an unknown outcome sets a quarantine. A command that failed with a known result never does. What it closes depends on the lost command:

| Lost command | Closed for | `resources` |
|---|---|---|
| A click, a key or another action in the page | Actions and scripts in this window | `ui/window/<label>` |
| `ipc_execute_command`, `ipc_emit_event` | IPC calls, and scripts in all windows | `backend` |
| A script without `readOnly` | Both of these | `backend`, `ui/window/<label>` |
| A workflow | Everything | `backend`, `ui` |

Snapshots, screenshots, searches, logs and scripts with `readOnly: true` still work, so you can check the state of the app.

A quarantine ends when one of these happens:

1. The page answers after all, whatever the answer says. After a reload of the page no answer comes any more.
2. You release it: `resources(action: "release", requestId: "...")`, or `tauri-connector resources release <requestId>` (`--all` for every one).
3. 60 seconds pass.
4. The app restarts.

None of these says that the lost command had no effect. Check the app before you repeat a write.

## Symptoms

### Connecting

| Problem | Fix |
|---|---|
| Connection refused | The app is not running, or it was built without the plugin. With the recommended setup the plugin is only there when you start the app with `bun run tauri:dev` (`tauri dev --features dev-connector`). `lsof -i :9555` shows who listens on the port |
| No MCP tools in Claude Code | The entry in `.mcp.json` needs `"type": "http"` next to `"url": "http://127.0.0.1:9556/mcp"`. Without `type` the server is skipped. The app must be running. If you start the client before the app, use the standalone server ([SETUP.md](../SETUP.md), Step 6) |
| Standalone MCP server fails with `app_identity_mismatch` after every app restart | Versions 0.17.0 to 0.17.12 kept the old process. Newer versions reconnect by themselves. With an old one, restart the MCP server |
| A port is taken, or you need a fixed port | See [Ports](../SETUP.md#ports). An exact port never falls back to another one: if it is busy, the connector does not start and `status` shows the app as `failed` with the reason |
| `stale_pid_file: ... refusing ...` or `... did not attach to it` | The nearby `.connector.json` names an app that is gone, so the client does not attach to the other app it found. Start your app again, delete the stale file if it is yours, or name the other app with `--app-id` or `--port`. `--any-app` (`TAURI_CONNECTOR_ANY_APP=1` for the standalone server) attaches to the only running app anyway |
| `ambiguous_app` or `project_mismatch` | Run `tauri-connector status` and look at `project=`. Pass `--project <name>`, or set `TAURI_CONNECTOR_PROJECT` (standalone server: `--project <name>` in `args`). Two apps with the same `productName` need different names: `ConnectorBuilder::new().project_name("...")` |
| `app_not_found` for a packaged `.app` opened from Finder or with `open` | It records itself in `<app data>/<identifier>/.tauri-connector/.connector.json`, which the CLI also reads. If it answers `unauthorized`, set the token. If its window is in the background, pass `--bring-to-front` |
| `unauthorized`, or `status` shows `unauthorized` | Workflows: the app has no token, or one shorter than 32 bytes, which is ignored. Inspection tools: the app has a token and the client did not send it. Set `TAURI_CONNECTOR_WORKFLOW_TOKEN` to the same value for the app and the client, or pass `authToken` to the embedded MCP server. `workflow_capabilities` reports `authentication.configured` |
| `status` shows `legacy_plugin`, or `capability_unavailable: ... older than 0.16.0` | The app has a plugin from before 0.16.0, which cannot identify itself. Upgrade the plugin and restart the app. Until then `--port <port>` connects without checking which app it is |
| `capability_unavailable` from `workflow` | The plugin is older than 0.15. Single commands and `batch` still work |
| A command or field is unknown to the app (`unknown variant`, `unknown field`) | The CLI or MCP server is newer than the app's plugin. [Upgrade the plugin](upgrade-and-smoke.md) |

### Acting on the page

| Problem | Fix |
|---|---|
| Acting on the wrong window | Pass `windowId` (CLI `--window-id`). The default is `main` |
| A click is reported but nothing happens | Look for `mismatch: true` and `hit` in the result: another element covers the target. Close the overlay, or click the covering element |
| A drag does nothing, or fails with `dropped: false` | Name the strategy ([which library needs which](debug-playbook.md#7-drag-and-drop-does-not-work)). Use more than 5 `steps` for libraries with a movement threshold, and a longer duration for slow ones |
| A menu or tooltip that opens on hover does not appear | It is made with CSS `:hover`, which synthetic events cannot trigger. Focus or click the element, or look at the hidden content with `webview_execute_js` |
| A text is on the page, but a snapshot does not show it, or a search does not find it | A snapshot with refs has no [plain text](snapshot-budget.md#plain-text). Use `webview_find_element(selector: "Order saved", strategy: "text")` or `tauri-connector find "Order saved" -s text` |
| A dialog is not in the snapshot | It is probably another window: `manage_window(action: "list")`, then pass its label |
| Page commands stop working after a reload | The plugin is older than 0.13.1. Upgrade it |

### Logs and screenshots

| Problem | Fix |
|---|---|
| Logs are empty | The plugin must be registered before the page loads. For the run before a restart use `read_log_file` with `previous: true`, or `logs --previous` |
| The IPC log is empty | Monitoring is off by default and works per window. Start it with `windowId` before the action. If the start fails with `observation_failed`, or `monitors[]` shows `applied: false`, the message says why. Often `connect-src` in the app's Content-Security-Policy lacks `ipc: http://ipc.localhost` |
| The screenshot is blank | Unlock the screen (`screen_locked`) or bring the window to the front (`window_not_visible`, or a `page_hidden` warning) |
| `capture_downscaled` warning | The image was over the pixel or byte limit and was made smaller. `downscale` says why and by how much, and `geometry.cssToImage` already includes the scale. For full resolution capture a smaller window or one element |
| The disk fills with screenshots | `tauri-connector artifacts prune --keep 50` or `artifact_prune(keep: 50)` |

### Building and versions

| Problem | Fix |
|---|---|
| `Permission connector:default not found` in `tauri build` | `tauri-build` loads every file in `src-tauri/capabilities/`. Move the connector's capability to `src-tauri/capabilities-dev/dev-connector.json` and add it at runtime ([SETUP.md](../SETUP.md), Steps 2 and 3) |
| `tauri build` still compiles the plugin | The dependency is not optional. Use the feature-gated setup. `doctor` prints the steps |
| `doctor` or `status` warns about several binaries, or a CLI that is older than the plugin | Remove the stale copy (often `~/.cargo/bin/tauri-connector`: `cargo uninstall connector-cli`, then `hash -r`). Upgrade the CLI with `brew update && brew upgrade tauri-connector` |
| The app's plugin is older than the CLI | [upgrade-and-smoke.md](upgrade-and-smoke.md) |
