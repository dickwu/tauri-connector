# Element picker

With `webview_select_element` the user points at an element in the running app. The element under the pointer is highlighted. A click or Enter confirms it; Escape or the button *Cancel selection* cancels. While the picker is open, the app does not see these clicks and keys. The app needs no extra script. `webview_get_pointed_element` and `pointed` (Alt+Shift+Click) are a separate feature.

A selection is an observation. It clicks nothing, changes no workflow and ends no quarantine. It is not permission to act on the element either: check the target again before you use it. The picker does not freeze the page. Listeners that the app registered on `window` before the connector, hover styles and timers still run.

If the app has a workflow token, the picker needs it.

## Use it

```bash
tauri-connector select-element                                   # start and wait up to 10 s
tauri-connector picker start --request-key pick-save --timeout-ms 60000
tauri-connector picker get PICKER_ID --wait-ms 10000
tauri-connector picker cancel PICKER_ID
```

Every command prints a JSON report on stdout, and the picker's id and key on stderr. Flags and exit codes: [cli-commands.md](../skill/references/cli-commands.md#element-picker). The same with MCP:

```json
{"action":"start","windowId":"main","requestKey":"pick-save","timeoutMs":60000,"waitMs":0}
```

```json
{"action":"get","pickerId":"PICKER_ID","waitMs":10000,"includeImage":true}
```

```json
{"action":"cancel","pickerId":"PICKER_ID"}
```

Over the WebSocket, put these arguments into an `inspection` request, with `authToken` if the app has a token:

```json
{"id":"1","type":"inspection","operation":"webview_select_element","args":{"action":"start","windowId":"main","requestKey":"pick-save"}}
```

The older request `type: "select_element"` does the same and also accepts `window_id`.

## Arguments

An unknown field, or one that does not belong to the action, is refused before anything appears in the page.

| Field | Action | Meaning |
|---|---|---|
| `action` | | `start`, `get` or `cancel`. Without it: start and wait up to 10 s |
| `windowId` | start | Default `main` |
| `requestKey` | start | 1 to 128 bytes. The CLI makes one if you do not |
| `timeoutMs` | start | 5000 to 120000, default 60000. Includes the time for the screenshot. `timeout` is the same |
| `waitMs` | start, get | 0 to 10000: how long this call waits for news. It does not extend `timeoutMs` |
| `pickerId` | get, cancel | The id that `start` returned |
| `captureScreenshot` | start | Default true |
| `screenshotSource` | start | `auto` (default), `webview_native`, `window_native` or `dom_rendering`. A source that you name is never replaced by another one |
| `includeImage` | start, get | Default false. Put the picture into the answer |

`captureScreenshot: false` cannot be combined with `screenshotSource` or `includeImage: true`.

**Lost answers.** If the answer to a start is lost, send the same start again. The same key with the same window, `timeoutMs` and screenshot options returns the same picker. It does not start again and gets no more time. With other options the call fails with `request_key_conflict`. `waitMs` and `includeImage` may differ. A key counts for one run of the app, as long as the picker's result is kept.

## The report

`status` says how the picker stands:

| `status` | Meaning |
|---|---|
| `created`, `installing` | The picker is being set up in the page |
| `awaiting_selection` | Waiting for the user |
| `selected` | The user has chosen; see `selection` |
| `cancelled` | The user or a client cancelled |
| `expired` | `timeoutMs` is over |
| `target_changed` | The page was reloaded or replaced, or its window closed |
| `failed` | See `error` |

`screenshot.status` and `cleanup.status` have their own progress. `screenshot.status` is `pending`, `captured`, `failed` (see [`screenshot.error`](#errors)), `cancelled` (the picker ended without a selection, or was cancelled before the picture was ready) or `not_requested` (`captureScreenshot: false`). When `resultComplete` is true, the selection and the picture are final. A cleanup that is `unconfirmed` by then can still become `confirmed` or `context_destroyed`. An element stays selected even if its picture fails. `retainedUntil` says how long the result can still be read.

`selection` has `tag`, `role`, `name`, `description`, `states`, `rect` (CSS pixels in the viewport), `visible`, `actionable` and up to five `locatorCandidates`. Each candidate matched exactly this element when the user chose it. No candidate means that no unique locator was found. The element's value is never included. For a password or another sensitive field the name, the description and the locators are left out too.

## Lifetime

- The app owns the picker, not the client that started it. If the client disconnects, the picker stays open until its time is over, and `get` reads it from any connection.
- A window has one picker at a time and an app has at most four. The app keeps 128 results, each for five minutes after its picker ended.
- After a reload the old picker is gone. If the user had already chosen, the selection stays, but its picture may be missing.
- Cancelling twice does no harm. An element that was already selected stays selected.

**Cleanup.** When a picker ends, its page has 5 s to hear about it and then 3 s to remove everything. `cleanup.status` is `pending`, `confirmed`, `context_destroyed` (the page is gone) or `unconfirmed`. In the last case the window stays reserved for up to a minute, because the page may still swallow clicks. `cleanup.holdExpiresInMs` says how long, `cleanup.error` says why, and the app keeps asking the page. To free the window at once, do one of these:

- Cancel again. This also ends a picker that waits for a key or mouse button to be released.
- Reload the page.
- Release the picker's entry: `tauri-connector resources release PICKER_ID`, or the MCP tool `resources` with `action: "release"` and the picker's id as `requestId`.

## What can be selected

Every visible element of the page, including disabled controls, images, and elements in open dialogs and popovers. An iframe, a canvas and an element with a shadow root can only be selected as a whole.

## The picture

The picture shows the selected element without the highlight. Nothing is scrolled, focused or resized for it, and passwords and other sensitive parts are [masked](../skill/references/mcp-tools.md#webview_screenshot). If a container cuts the element off, for example a scrolled list, the picture ends there and `screenshot.geometry.clipped` is `true`. `selection.rect` is still the whole box. It is a PNG in the app's memory. `get` returns this picture; it never takes a new one. Read it with `includeImage: true`, with `artifact_read` and the `screenshot.artifactId`, or with `tauri-connector artifacts show ARTIFACT_ID --save`. A picture over 3 MiB is scaled down until it fits.

## Errors

A refused call has one of these codes, and nothing changed in the page:

| Code | Meaning |
|---|---|
| `invalid_arguments` | A wrong or unknown field |
| `unauthorized` | The token is missing or wrong |
| `resource_busy` | Something else uses the window; `holders` names it |
| `picker_limit_reached`, `picker_registry_full` | Four open pickers, or 128 kept results. Finish or cancel one, or wait |
| `request_key_conflict` | The key belongs to a picker with other options |
| `window_not_ready` | There is no window with this label |
| `origin_not_injected` | The window shows a page that the plugin does not run in |
| `picker_not_found`, `picker_gone` | An unknown id, or a result that is no longer kept |

A picker that failed later has a code in `error`:

| Code | Meaning |
|---|---|
| `input_isolation_unavailable` | The page cannot keep clicks from the app, because the connector was not there when the page began to load. Reload the page |
| `picker_gesture_in_progress` | A key or mouse button was held down. Release it and start again |
| `picker_install_failed`, `picker_failed` | The picker's script could not be set up, or failed |
| `selection_metadata_rejected` | The description of the element was incomplete or too large |
| `window_not_visible`, `screen_locked`, `page_navigating` and others | The page could not be reached ([troubleshooting.md](../skill/references/troubleshooting.md#error-codes)) |

In `cleanup.error`: `cleanup_unconfirmed`, or `picker_gesture_in_progress` if a key or mouse button is still held down.

In `screenshot.error`:

| Code | Meaning |
|---|---|
| `capture_context_changed` | The page or the element changed before the picture was taken |
| `geometry_timeout`, `geometry_unknown` | The page did not say in time, or it is not clear, where the element is in the picture |
| `capture_timeout`, `expired` | The picker's time was over first |
| `capture_not_ready` | The page was still loading, or its window is minimized |
| `capture_backend_unavailable` | The app does not have this screenshot source |
| `capture_target_ambiguous` | Several windows of the app have the same title and place. Use `webview_native` |
| `capture_budget_exceeded` | The picture is larger than the app may keep |
| `redaction_unavailable` | Sensitive parts could not be masked, so the picture was dropped |

How the picker was tested on each system is recorded in [upgrade-implementation-status.md](upgrade-implementation-status.md).
