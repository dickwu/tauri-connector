# How the inspection tools work

The inspection tools tell which app answers and whether it is healthy, let a person point at an element, take pictures with masks, and record IPC calls. This page explains how the plugin does it. How to use them is in [mcp-tools.md](../skill/references/mcp-tools.md) and [cli-commands.md](../skill/references/cli-commands.md).

They were added in 0.16.0 next to [workflows](workflow-design.md). They share the token with workflows, but neither the journal nor the runs.

## One service, four ways in

```text
CLI ─────────────┐
                 ├─ ConnectorClient::inspect ─ WebSocket "inspection" ─┐
Standalone MCP ──┘                                                     │
Own WebSocket client ──────────────────────────────────────────────────┤
MCP server in the app ─────────────────────────────────────────────────┤
                                                                       ▼
                                                        mcp_tools::inspection_call
                                                             check the token
                                                                       │
                                          picker, capture, screenshot, health, identity
```

The plugin owns all state: open pickers, capture sessions and pictures. The CLI and the standalone MCP server add the token from their environment, check `inspectionProtocolVersion: 1` and the identity of the app, and forward one command. None of them sends a command again after a timeout or a lost connection. MCP texts and images are only built where the MCP answer is written.

A WebSocket client sends:

```json
{ "id": "1", "type": "inspection", "operation": "runtime_health", "args": { "windowId": "main", "depth": "runtime", "timeoutMs": 2000 } }
```

If the app has a token, it belongs into `args.authToken`. The operations are `app_identity`, `runtime_health`, `webview_select_element`, `webview_screenshot`, `ipc_capture`, `ipc_query`, `artifact_read`, `artifact_list`, `artifact_compare` and `artifact_prune`. The older request `select_element` leads to the same picker.

## Token

Without a workflow token in the app these tools need none. With one, it is checked at the start of a call and again before the answer goes out. If the app changes or removes the token, open pickers and capture sessions end, and stored pictures can no longer be read. The token never reaches the page. Clients with the same token see each other's pickers and pictures: it is one shared access, not one per user.

## Which app, which page

A reload or a new window with the old label must not be mistaken for what was there before. So the plugin gives each of them its own id:

| Id | New for each |
|---|---|
| `appInstanceId` | Start of the app |
| `windowInstanceId` | Window, also if it has the label of a closed one |
| `pageEpoch` | Page load |
| `runtimeId` | Installation of the page script |

Ids of pickers, capture sessions and pictures contain the app instance, so the wrong app refuses them. The record files that lead a client to an app are only a hint: the client asks the app who it is before it sends anything else. How it chooses is described in [cli-commands.md](../skill/references/cli-commands.md#which-app-a-command-uses).

The page script for these tools is installed when one of them first needs it. Then the plugin only sends short calls to it. `runtime_health` never installs it, so `runtime_not_installed` is normal on a fresh page. It checks the socket, the connection to the page and the script one after the other. A good answer does not prove that an earlier command had no effect, and a timeout does not prove a deadlock.

## Element picker

Rules and results are described in [webview-select-element.md](webview-select-element.md).

- The plugin reserves the request key and the window before it opens the picker in the page. Until the picker ends, other commands that change this window wait.
- It keeps the deadline and the result. A client can disconnect and read the result later.
- Exactly one of selection, cancellation, deadline and page change decides the result. A picture that is finished later does not change it.
- If the page does not confirm that the picker is gone, its window stays reserved for up to 60 seconds. It can be released like a [quarantine](../skill/references/troubleshooting.md#busy-windows-and-quarantines).

## Pictures

`webview_screenshot`, the plain `screenshot` command and the picker use the same code in `plugin/src/screenshot/`:

1. Ask the page for its geometry, the target and everything that must be black.
2. Take the picture. `auto` tries the picture of the WebView, then the one of the window, then drawing from the DOM. For an element that the window does not show completely, drawing from the DOM comes first. A source that the caller named is never replaced.
3. Ask the page again. If something moved, repeat, up to three times.
4. Black out the masks, crop, scale and encode the picture. It is never stored or sent without its masks.

If the plugin cannot find out what to black out, there is no picture. The only exception is the plain command for the whole page. If the page does not answer, keeps loading or reloading, or is completely covered by other windows, the command returns a picture of the window with `pipeline: "legacy"`, in which nothing is blacked out, and says so.

The page is asked before and after, not at the same moment. A picture from `dom_rendering` is drawn by the browser and does not prove what was visible on the screen.

Pictures of these tools stay in memory for five minutes: at most 128 pictures or 32 MiB, and the oldest make room for new ones. They get into a file only if the caller asks for it. Over MCP a picture is a separate image block. If it cannot be shown, `imageOmissionReason` says why: `image_unavailable`, `redaction_not_verified`, `unsupported_image_type` or `image_too_large`.

## IPC capture

`ipc_monitor` and `ipc_capture` use the same script in the page, which observes `invoke` calls (`plugin/src/capture/page.js`). It passes on arguments, options, results and errors as they are. The difference is where the records go:

| | `ipc_monitor` | `ipc_capture` |
|---|---|---|
| Records | The log file `ipc.log`, for everyone | A session in memory that belongs to its caller |
| Content | Command, arguments, duration, error | By default only the command, the time and how the call ended |
| Ends | When it is turned off | After ten minutes at the latest, or when stopped |
| After a page load | Turned on again | Turned on again if `followPages` is set |

What `preview` may show is decided by the app through `TAURI_CONNECTOR_CAPTURE_PREVIEW_COMMANDS` and `TAURI_CONNECTOR_CAPTURE_PREVIEW_PATHS`, not by the page or the caller. Both tools see calls from the page. They do not see what a command does in Rust, and a successful call does not prove that data was stored.

## What was tested

[upgrade-implementation-status.md](upgrade-implementation-status.md) lists what was tested, on which platform, and with which result.
