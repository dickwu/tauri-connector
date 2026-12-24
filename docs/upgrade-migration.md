# Migration notes

What an upgrade can ask of you. For the upgrade itself follow [upgrade-and-smoke.md](../skill/references/upgrade-and-smoke.md). Rebuild the app afterwards: the plugin and its permissions (`connector:default`) are compiled into it. A newer CLI or MCP server does not change a running app.

## From 0.17.12 or older

- **CLI and plugin together:** update both and rebuild the app. With an app that still has the plugin 0.17.12 or older, `check` and `uncheck`, also as `locator --action`, `select`, `scrollintoview` and `scroll` without a target fail with `capability_unavailable`, although the old CLI could do them.
- **Standalone MCP server:** `tauri-connector update` replaces only the CLI. Update `tauri-connector-mcp` with `brew update && brew upgrade tauri-connector` or `cargo install connector-mcp-server --locked`.
- **Skill for coding agents:** run `npx skills add dickwu/tauri-connector` again, with `-g` for a copy in your home folder. It replaces the old copy, which describes the old behaviour and shows an `.mcp.json` entry that Claude Code skips.
- **Hook:** run `tauri-connector hook install` once more if you use it. Claude Code ignored the entry that these versions wrote, so the hook never ran.
- **`.mcp.json`:** add `"type": "http"` to each entry that has a `url`. Claude Code skips an entry without it.
- **Scripts with the CLI:** a command whose target is missing, or whose action fails in the page, exits 1. `artifacts show` names the file of a picture and no longer prints base64. Refs do not start at `e0` in each snapshot any more, so read them from its output. Some fields in the output have new names.
- **MCP calls:** an argument that the tool does not know is an error. `webview_dom_snapshot` returns the table `refs` only with `includeRefs: true`.
- **Screenshots:** `canvas`, `video` and frames of the same origin are no longer blacked out. Put `data-connector-sensitive` on those that show secrets.
- **Capabilities:** if yours lists the connector's permissions one by one, add `connector:allow-page-ready`.

`tauri-connector doctor` finds a hook, an `.mcp.json` and copies of the skill that need this, and prints what to do. The [release notes](release-notes/) of the version after 0.17.12 have the details and everything else that changed.

**Back to 0.17.12:** the old version refuses every new workflow run with `resource_busy` if the journal has 1000 runs or more. In that case quit the app, move the folder `workflow` out of its [log directory](../README.md#how-it-works) and start the app again. It then has an empty journal and no longer knows the earlier runs and their `runKey`s.

## From 0.15 or older

Version 0.16.0 added the inspection API: the app's identity, health checks, the element picker, protected screenshots and IPC capture sessions. The rest of this page is for apps that still have an older plugin, and for people who write their own client. The tools are described in the [MCP tools reference](../skill/references/mcp-tools.md), the design in [inspection-design.md](inspection-design.md).

### Older plugins

A plugin that has the API answers `bridge_status` with `inspectionProtocolVersion: 1`. The clients check this first. With an older plugin the inspection commands fail with `capability_unavailable`; the clients never imitate them with JavaScript. All other commands still work.

An older plugin cannot say which app it is. `--project`, `--app-id`, `--app-instance-id` and `--pid-file` therefore do not work with it. Name its port: `--port <port>`.

### Token

If the app has a workflow token, the inspection API needs it too:

- The CLI and the standalone MCP server read `TAURI_CONNECTOR_WORKFLOW_TOKEN`.
- The MCP server in the app and the WebSocket take `authToken` in the arguments.

If the app has no token, the inspection API works without one. The page never gets the token. Everybody who has it sees the same pickers, sessions and pictures.

### App instances

Every run of an app is an *instance* with its own `appInstanceId` (`tauri-connector identity`). `--app-instance-id` or `TAURI_CONNECTOR_APP_INSTANCE_ID` selects exactly one.

- `.connector.json` only says where to look. What the app answers decides. If several apps fit equally well, the command fails with `ambiguous_app` ([rules](../skill/references/cli-commands.md#which-app-a-command-uses)).
- The ids of pickers, capture sessions and protected pictures contain the instance. After a restart of the app they are void.
- The CLI remembers which instance started a workflow run, in `~/.cache/tauri-connector/instance-bindings`, so that `workflow get`, `cancel` and `resume` reach the same one. This does not exist on Windows. Without it, pass `--app-instance-id` with the id from the run's report.
- The standalone MCP server stays with the app that it chose first. When the app restarts, the server connects to the new instance by itself. Versions 0.17.0 to 0.17.12 did not: they failed with `app_identity_mismatch` until the server was restarted too.

### What changed for existing calls

| Call | Since 0.16.0 |
|---|---|
| `webview_select_element` | Opens a real [element picker](webview-select-element.md) in the app. Alt+Shift+Click still works; its result comes from `webview_get_pointed_element` |
| Screenshots with `source`, `target`, `redaction`, `includeImage`, `bringToFront` or `timeoutMs` | On the WebSocket they need `"type": "inspection"` and `"operation": "webview_screenshot"`. The plain `"type": "screenshot"` refuses these fields |
| `artifact_read`, `artifact_compare` | Also take the ids of protected pictures. Such a picture is only in the app's memory, for a few minutes |
| `ipc_monitor`, `ipc_get_captured` | Still work. `ipc_capture` and `ipc_query` are separate: they record in sessions of their own, and stopping or clearing one does not affect the others |

IPC capture sessions show the type and size of arguments and results. To see parts of the values, allow them in the app's environment with `TAURI_CONNECTOR_CAPTURE_PREVIEW_COMMANDS` and `TAURI_CONNECTOR_CAPTURE_PREVIEW_PATHS`. `nextCursor` is an opaque string: pass it on as it is.

### The WebSocket envelope

All inspection operations use the same envelope:

```json
{"id": "request-1", "type": "inspection", "operation": "webview_select_element", "args": {"action": "start", "windowId": "main", "requestKey": "pick-1", "captureScreenshot": false}}
```

Add `authToken` to `args` if the app has a token. The operations are `app_identity`, `runtime_health`, `webview_select_element`, `webview_screenshot`, `ipc_capture`, `ipc_query`, `artifact_read`, `artifact_list`, `artifact_compare` and `artifact_prune`. The older `"type": "select_element"` reaches the same picker and follows the same rules. Workflows keep `"type": "workflow"`.
